//! Session briefing requests (#712).
//!
//! The digest is compiled from state already in memory and costs
//! no request. The only path to a model starts at the pilot's
//! "Generate briefing" click, which records the hash of the digest
//! on screen. This drain runs after the reminder ledger has caught
//! up with the frame, recompiles the digest, and spawns one request
//! only if the digest still has that hash; otherwise the click is
//! dropped and the pilot is asked to look again. A request that is
//! invalidated before it runs reads no key and sends nothing, and
//! its answer lands only while the generation and the digest hash
//! both still match. Demo mode answers in memory and builds neither
//! a transport nor a key store call.

use super::{BackendMsg, MimirApp};
use crate::ai::session_briefing::{
    self as brief, Briefing, BriefingError, CancelFlag, Transmission,
};
use crate::ai::{AiConfig, AiError, AiMode, ChatTransport, SecretStore};
use crate::app::{session, state::View};

/// Shown when the digest moved between the click and the send.
const RECONFIRM: &str =
    "The digest changed before anything was sent. Check it, then generate again.";

impl MimirApp {
    /// Recompile the digest from the state as it is now.
    pub(super) fn refresh_session_briefing(&mut self) -> bool {
        let catalogues = self
            .fitting_types
            .as_deref()
            .zip(self.dogma_catalogue.as_deref());
        session::refresh_briefing(&mut self.state, &self.sde, catalogues, &self.resolver)
    }

    pub(super) fn drain_session_briefing(&mut self) {
        let secrets = self.ai_secrets.clone();
        self.drain_session_briefing_with(crate::ai::ReqwestTransport, secrets);
    }

    /// The drain with its transport and key store supplied, so a
    /// test can count every use of either.
    fn drain_session_briefing_with<T, S>(&mut self, transport: T, secrets: S)
    where
        T: ChatTransport + 'static,
        S: SecretStore + 'static,
    {
        if std::mem::take(&mut self.state.session_briefing.configure_requested) {
            tracing::info!("[AI] session briefing configure drained; activating Settings view");
            self.activate_view(View::Settings);
        }
        let Some(shown) = self.state.session_briefing.generate_requested.take() else {
            return;
        };
        if self.state.session_briefing.in_flight {
            tracing::debug!("[AI] session briefing already in flight; extra request dropped");
            return;
        }
        // The request is built from the facts as they are now, not
        // as they were last painted, and only if they are the facts
        // the pilot was looking at when they clicked.
        self.refresh_session_briefing();
        let b = &mut self.state.session_briefing;
        let (Some(digest), Some(hash)) = (b.digest.clone(), b.digest_sha256.clone()) else {
            return;
        };
        b.briefing = None;
        b.rejections.clear();
        b.error = None;
        b.transmission = Transmission::NotSent;
        if hash != shown {
            tracing::info!("[AI] session briefing click dropped: the digest changed first");
            b.error = Some(RECONFIRM.to_string());
            return;
        }
        if digest.actions.is_empty() {
            tracing::debug!("[AI] session briefing click dropped: nothing to brief");
            return;
        }
        if self.state.demo {
            match brief::demo_briefing(&digest) {
                Ok(briefing) => {
                    tracing::info!(
                        "[AI] demo session briefing answered offline bullets={}",
                        briefing.bullets.len()
                    );
                    b.briefing = Some(briefing);
                }
                Err(BriefingError::Rejected(reasons)) => b.rejections = reasons,
                Err(error) => b.error = Some(error.to_string()),
            }
            b.transmission = Transmission::Demo;
            return;
        }
        let Some(runtime) = self.runtime.as_ref() else {
            b.error = Some("The AI briefing is unavailable in this session.".to_string());
            return;
        };
        let config = AiConfig {
            mode: self.state.combat_aar.ai_mode,
            base_url: self.state.combat_aar.ai_base_url.trim().to_string(),
            model: self.state.combat_aar.ai_model.trim().to_string(),
            timeout_seconds: AiConfig::default().timeout_seconds,
        };
        b.generation = b.generation.wrapping_add(1);
        b.in_flight = true;
        b.transmission = Transmission::Pending;
        b.request_sha256 = Some(hash.clone());
        let cancel = CancelFlag::default();
        b.cancel = Some(cancel.clone());
        let generation = b.generation;
        let tx = self.tx.clone();
        tracing::info!(
            "[AI] session briefing spawned from explicit action actions={}",
            digest.actions.len()
        );
        let task = runtime.spawn(async move {
            let outcome =
                brief::generate_briefing(&config, &transport, &secrets, &digest, &cancel).await;
            // What the keychain read showed, when there was one.
            let key_found = match (&outcome, config.mode) {
                (Err(BriefingError::Provider(AiError::MissingKey)), _) => Some(false),
                (Ok(_), AiMode::Byok) => Some(true),
                (Err(error), AiMode::Byok) if error.was_sent() => Some(true),
                _ => None,
            };
            tx.send(BackendMsg::SessionBriefingFinished {
                generation,
                digest_sha256: hash,
                key_found,
                outcome,
            });
        });
        self.state.session_briefing.task = Some(task.abort_handle());
    }

    /// Accept an answer only while it still belongs: same mode,
    /// same generation, and the digest it was checked against is
    /// the digest the facts compile to now.
    pub(super) fn land_session_briefing(
        &mut self,
        generation: u64,
        digest_sha256: String,
        key_found: Option<bool>,
        outcome: Result<Briefing, BriefingError>,
    ) {
        self.refresh_session_briefing();
        let demo = self.state.demo;
        let b = &mut self.state.session_briefing;
        let current = !demo
            && b.in_flight
            && generation == b.generation
            && b.request_sha256.as_deref() == Some(digest_sha256.as_str())
            && b.digest_sha256.as_deref() == Some(digest_sha256.as_str());
        if !current {
            tracing::debug!("[AI] dropping stale session briefing landing");
            return;
        }
        b.in_flight = false;
        b.request_sha256 = None;
        b.cancel = None;
        b.task = None;
        b.transmission = Transmission::after(&outcome);
        match outcome {
            Ok(briefing) if briefing.digest_sha256 == digest_sha256 => {
                tracing::info!(
                    "[AI] session briefing landed bullets={}",
                    briefing.bullets.len()
                );
                b.briefing = Some(briefing);
            }
            Ok(_) => {
                tracing::warn!("[AI] session briefing bound to another digest; dropped");
                b.transmission = Transmission::Failed;
                b.error =
                    Some("The answer was checked against other facts and was dropped.".into());
            }
            Err(BriefingError::Rejected(reasons)) => {
                tracing::warn!("[AI] session briefing withheld reasons={}", reasons.len());
                b.rejections = reasons;
            }
            Err(error) => {
                tracing::warn!("[AI] session briefing failed");
                b.error = Some(error.to_string());
            }
        }
        if let Some(present) = key_found {
            // The explicit request read the keychain, so the key's
            // status is now a fact the other AI views can use.
            self.state.combat_aar.ai_key_present = present;
            self.state.combat_aar.ai_key_checked = true;
            tracing::debug!("[AI] byok key status learned from a request present={present}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::session_briefing::{
        briefing_configured, ActionKind, FocusCode, KeyStatus, ReasonCode, SessionDigest,
        DEMO_MODEL_ID,
    };
    use crate::ai::{AiError, AiMode, ChatRequest};
    use crate::app::shell::Backends;
    use crate::auth::token_store::TokenStore;
    use crate::portraits::PortraitService;
    use crate::storage::coverage::{self, Record, Source, Status};
    use crate::storage::{
        db,
        repositories::{self, CharacterRow, TokenMetaRow},
    };
    use crate::EsiClient;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    const SOL: i64 = 2_100_000_002;
    const VALE: i64 = 2_100_000_001;
    const NOW: i64 = 1_797_364_800;
    const KEY: &str = "briefing-test-bearer-not-a-secret";
    const ENDPOINT: &str = "https://api.example.com/v1";
    const SCOPES: &str = "esi-sentinel-scope.read_everything.v1";
    const JOB_SCOPE: &str = "esi-industry.read_character_jobs.v1";

    /// Local transport double. It counts calls, keeps each body,
    /// and answers with whatever the test last told it to. While
    /// `hold` is set a call waits inside the transport, the way a
    /// request waits on a slow endpoint, until it is released.
    #[derive(Clone, Default)]
    struct Wire {
        calls: Arc<AtomicUsize>,
        bodies: Arc<Mutex<Vec<String>>>,
        answer: Arc<Mutex<String>>,
        hold: Arc<AtomicBool>,
        release: Arc<tokio::sync::Notify>,
        /// Calls that were dropped before they answered.
        abandoned: Arc<AtomicUsize>,
    }

    impl Wire {
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
        fn abandoned(&self) -> usize {
            self.abandoned.load(Ordering::SeqCst)
        }
        fn answer(&self, payload: String) {
            *self.answer.lock().unwrap() =
                serde_json::json!({ "choices": [{ "message": { "content": payload } }] })
                    .to_string();
        }
    }

    impl ChatTransport for Wire {
        async fn post_chat(&self, request: ChatRequest) -> Result<String, AiError> {
            struct Pending(Arc<AtomicUsize>, bool);
            impl Drop for Pending {
                fn drop(&mut self) {
                    if !self.1 {
                        self.0.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.bodies.lock().unwrap().push(request.body_json);
            let mut pending = Pending(self.abandoned.clone(), false);
            if self.hold.load(Ordering::SeqCst) {
                self.release.notified().await;
            }
            pending.1 = true;
            Ok(self.answer.lock().unwrap().clone())
        }
    }

    /// Local key store double: counts every access of any kind.
    #[derive(Clone)]
    struct Keys {
        reads: Arc<AtomicUsize>,
        held: Arc<AtomicBool>,
    }

    impl Default for Keys {
        fn default() -> Self {
            Self {
                reads: Arc::default(),
                held: Arc::new(AtomicBool::new(true)),
            }
        }
    }

    impl Keys {
        fn reads(&self) -> usize {
            self.reads.load(Ordering::SeqCst)
        }
    }

    impl SecretStore for Keys {
        fn has_key(&self) -> bool {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.held.load(Ordering::SeqCst)
        }
        fn get_key(&self) -> Option<String> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.held.load(Ordering::SeqCst).then(|| KEY.to_string())
        }
        fn set_key(&self, _: &str) -> Result<(), String> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            Err("read-only double".to_string())
        }
        fn delete_key(&self) -> Result<(), String> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            Err("read-only double".to_string())
        }
    }

    struct Rig {
        app: MimirApp,
        wire: Wire,
        keys: Keys,
        db: Arc<Mutex<rusqlite::Connection>>,
        _dir: tempfile::TempDir,
    }

    impl Rig {
        fn drain(&mut self) {
            self.app
                .drain_session_briefing_with(self.wire.clone(), self.keys.clone());
        }

        /// What the Generate button does: remember the hash of the
        /// digest that is on screen.
        fn press(&mut self) {
            self.app.refresh_session_briefing();
            let b = &mut self.app.state.session_briefing;
            b.generate_requested = b.digest_sha256.clone();
            assert!(b.generate_requested.is_some(), "a digest is on screen");
        }

        fn click(&mut self) {
            self.press();
            self.drain();
        }

        /// One whole frame of the app, without painting it.
        fn frame(&mut self) {
            let ctx = egui::Context::default();
            let _ = ctx.run_logic(&egui::RawInput::default(), |ctx| self.app.begin_frame(ctx));
        }

        /// Let the spawned request run as far as it can.
        fn settle(&self) {
            let rt = self.app.runtime.as_ref().unwrap();
            rt.block_on(async {
                for _ in 0..32 {
                    tokio::task::yield_now().await;
                }
            });
        }

        /// Land whatever the request sent back, the way a frame does.
        fn land(&mut self) {
            self.settle();
            self.app.drain_requests();
        }

        /// Land only the briefing's own message, so nothing else a
        /// frame does can be mistaken for the briefing's work.
        fn land_briefing_only(&mut self) {
            self.settle();
            while let Ok(message) = self.app.rx.try_recv() {
                if let BackendMsg::SessionBriefingFinished {
                    generation,
                    digest_sha256,
                    key_found,
                    outcome,
                } = message
                {
                    self.app
                        .land_session_briefing(generation, digest_sha256, key_found, outcome);
                }
            }
        }

        fn alive(&self) -> usize {
            let rt = self.app.runtime.as_ref().unwrap();
            rt.block_on(async {
                tokio::task::yield_now().await;
                rt.metrics().num_alive_tasks()
            })
        }

        fn digest(&mut self) -> SessionDigest {
            self.app.refresh_session_briefing();
            self.app.state.session_briefing.digest.clone().unwrap()
        }

        /// A grounded answer for the first action of the digest.
        fn grounded(&mut self) -> String {
            let digest = self.digest();
            let first = &digest.actions[0];
            serde_json::json!({
                "focus": FocusCode::for_action(first).code(),
                "bullets": [{
                    "action_key": first.key,
                    "reason": ReasonCode::for_action(first).unwrap().code(),
                    "due_utc": first.due_utc(),
                    "minutes": first.minutes,
                    "training_minutes": first.training_minutes,
                    "isk": first.isk,
                    "shortage_units": first.shortage_units,
                }],
            })
            .to_string()
        }

        fn cover(&mut self, source: Source, status: Status) {
            self.app.state.coverage.records.insert(
                (SOL, source),
                Record {
                    owner: SOL,
                    source,
                    status,
                    requested_at: NOW,
                    completed_at: NOW,
                    observed_at: Some(NOW),
                    expires_at: Some(NOW + 600),
                    retry_at: None,
                    etag: None,
                    pages: 1,
                    expected: Some(1),
                    count: 1,
                },
            );
        }

        /// The reminder clocks in the digest, in rank order.
        fn clocks(&mut self) -> Vec<ActionKind> {
            let digest = self.digest();
            let clocks = digest.actions.iter().filter(|a| a.kind.is_clock());
            clocks.map(|a| a.kind).collect()
        }
    }

    fn pilots() -> [CharacterRow; 2] {
        [(VALE, "Vale"), (SOL, "Sol")].map(|(id, name)| CharacterRow {
            character_id: id,
            name: name.into(),
            ..Default::default()
        })
    }

    /// A live app on a database in a temporary folder. `seed` runs
    /// on that database before the app is built, and the counting
    /// key store is handed to the app as it is built, so it sees
    /// startup itself. The ESI client resolves no host, so nothing
    /// else can leave.
    fn boot(seed: impl FnOnce(&rusqlite::Connection)) -> Rig {
        struct NoNetwork;
        impl reqwest::dns::Resolve for NoNetwork {
            fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
                Box::pin(async { Err("offline test".into()) })
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path: &Path = dir.path();
        let http = reqwest::Client::builder()
            .no_proxy()
            .dns_resolver(Arc::new(NoNetwork))
            .build()
            .unwrap();
        let conn = db::open_db(&path.join("vardis.db")).unwrap();
        seed(&conn);
        let backends = Backends {
            esi: Arc::new(EsiClient::with_http(
                http,
                "https://briefing.invalid/".into(),
            )),
            db: Arc::new(Mutex::new(conn)),
            token_store: Arc::new(TokenStore::file_only(path.join("tokens.json"))),
            jwt_verifier: None,
            portraits: Arc::new(PortraitService::new(path.to_owned())),
        };
        let db = backends.db.clone();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let keys = Keys::default();
        let app = MimirApp::with_ai_secrets(
            false,
            Default::default(),
            Some(rt),
            Some(backends),
            Arc::new(keys.clone()),
        );
        Rig {
            app,
            wire: Wire::default(),
            keys,
            db,
            _dir: dir,
        }
    }

    /// Two linked pilots with Sol active, one of Sol's industry
    /// jobs due in five minutes and a skill level due in ten, and a
    /// bring-your-own-key route configured.
    fn arm(rig: &mut Rig) {
        let app = &mut rig.app;
        app.state.scout.clock = Some(NOW);
        if app.state.characters.is_empty() {
            app.state.characters.extend(pilots());
        }
        app.state.active_character_id = Some(SOL);
        let entry = |kind: &str, at: i64| {
            serde_json::json!({
                "kind": kind, "at": at, "observed": null, "phase": "Pending",
                "cancelled": false, "sequence": 0, "attempt": 0
            })
        };
        app.state.deadlines.pilots.insert(
            SOL,
            serde_json::from_value(serde_json::json!({
                "enabled": ["Job", "Skill"],
                "entries": {
                    "job:7654321": entry("Job", NOW + 300),
                    "skill:3300:4": entry("Skill", NOW + 600),
                },
                "namespace": "n", "grant": 0
            }))
            .unwrap(),
        );
        app.state.combat_aar.ai_mode = AiMode::Byok;
        app.state.combat_aar.ai_base_url = ENDPOINT.into();
        app.state.combat_aar.ai_model = "test-model".into();
        app.state.session.open = true;
        app.state.session_briefing.open = true;
        rig.cover(Source::Jobs, Status::Complete);
        rig.cover(Source::Skills, Status::Complete);
        let answer = rig.grounded();
        rig.wire.answer(answer);
    }

    /// The usual rig: an app that started on an empty database and
    /// was then armed, so nothing but the briefing has work to do.
    fn rig() -> Rig {
        let mut rig = boot(|_| {});
        assert!(rig.app.state.characters.is_empty());
        // Startup: one frame's worth of drains with nobody signed in.
        rig.app.drain_requests();
        let b = &rig.app.state.session_briefing;
        assert!(!b.in_flight && b.generation == 0 && b.briefing.is_none());
        arm(&mut rig);
        assert_eq!(
            rig.clocks(),
            [ActionKind::IndustryJob, ActionKind::SkillFinish]
        );
        rig
    }

    /// Every value of every table, as text.
    fn dump(conn: &rusqlite::Connection) -> String {
        use rusqlite::types::ValueRef;
        let mut names = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap();
        let tables: Vec<String> = names
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let mut out = String::new();
        for table in tables {
            out.push_str(&format!("== {table}\n"));
            let mut rows = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
            let width = rows.column_count();
            let mut rows = rows.query([]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                for column in 0..width {
                    match row.get_ref(column).unwrap() {
                        ValueRef::Null => out.push_str("null"),
                        ValueRef::Integer(n) => out.push_str(&n.to_string()),
                        ValueRef::Real(n) => out.push_str(&n.to_string()),
                        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
                            out.push_str(&String::from_utf8_lossy(bytes))
                        }
                    }
                    out.push('|');
                }
                out.push('\n');
            }
        }
        out
    }

    #[derive(Clone)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
        type Writer = Capture;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// Run `work` and return every log line it wrote on this thread.
    fn logs_of(work: impl FnOnce()) -> String {
        // A second logger makes every log line ask each thread
        // whether anyone listens, instead of trusting the first
        // thread's answer for the rest of the process.
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(Capture(captured.clone()))
            .finish();
        tracing::subscriber::with_default(subscriber, work);
        let bytes = captured.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    /// The key store is in place before the app exists, and the
    /// app starts on a database that already holds linked pilots.
    /// Nothing it does on its own reads the key: not startup, not
    /// its first frames, not moving between views, and not a
    /// request that is refused on this device.
    #[test]
    fn a_populated_live_app_reads_no_key_at_startup_in_navigation_or_for_refused_requests() {
        let mut rig = boot(|conn| {
            for pilot in pilots() {
                repositories::upsert_character(conn, &pilot).unwrap();
                repositories::set_token_meta(
                    conn,
                    &TokenMetaRow {
                        character_id: pilot.character_id,
                        scopes: SCOPES.into(),
                        ..Default::default()
                    },
                )
                .unwrap();
            }
            // A saved bring-your-own-key route, as a returning
            // pilot would have.
            repositories::set_setting(conn, "ai_mode", "byok").unwrap();
        });
        let linked: Vec<i64> = rig
            .app
            .state
            .characters
            .iter()
            .map(|c| c.character_id)
            .collect();
        assert_eq!(linked.len(), 2, "startup loaded the linked pilots");
        assert!(linked.contains(&SOL) && linked.contains(&VALE));
        assert_eq!(rig.keys.reads(), 0, "building the app read the key");
        // The key's status is unknown, not "missing".
        assert!(!rig.app.state.combat_aar.ai_key_checked);

        // The first frames, with whatever startup queued.
        for _ in 0..3 {
            rig.frame();
            rig.settle();
            rig.app.drain_requests();
        }
        assert_eq!(rig.keys.reads(), 0, "the first frames read the key");

        // Moving between every view, the panel open, each window.
        arm(&mut rig);
        for view in View::ALL {
            rig.app.activate_view(view);
            rig.app.drain_requests();
            rig.settle();
        }
        for minutes in [20, 120, 60] {
            rig.app.state.session_briefing.choose_window(minutes);
            assert!(!rig.digest().actions.is_empty());
            rig.app.drain_session_briefing();
        }
        assert_eq!(rig.keys.reads(), 0, "navigation read the key");
        assert!(!rig.app.state.combat_aar.ai_key_checked);

        // Requests the app's own drain refuses on this device.
        let mut no_model = (AiMode::Byok, ENDPOINT, "  ");
        no_model.2 = " ";
        for (mode, url, model) in [
            (AiMode::Byok, "http://api.example.com/v1", "m"),
            (AiMode::Byok, "http://192.168.1.20:11434/v1", "m"),
            (AiMode::Byok, "http://2130706433/v1", "m"),
            (AiMode::Byok, "http://localhost./v1", "m"),
            (AiMode::Byok, "ftp://localhost/v1", "m"),
            (AiMode::Byok, "", "m"),
            no_model,
        ] {
            rig.app.state.combat_aar.ai_mode = mode;
            rig.app.state.combat_aar.ai_base_url = url.into();
            rig.app.state.combat_aar.ai_model = model.into();
            rig.press();
            rig.app.drain_session_briefing();
            assert!(rig.app.state.session_briefing.in_flight, "{url}: queued");
            rig.land();
            let b = &rig.app.state.session_briefing;
            assert!(!b.in_flight && b.briefing.is_none(), "{url}");
            assert!(b.error.is_some(), "{url}: the refusal is shown");
            assert_eq!(b.transmission, Transmission::Refused, "{url}");
            assert_eq!(rig.keys.reads(), 0, "{url}: the key was read");
            assert!(!rig.app.state.combat_aar.ai_key_checked, "{url}");
        }

        // Control: the store the app was built with is the one its
        // requests use. A request that passes its checks reads the
        // key once, and only then. The endpoint is a socket this
        // test owns on this machine; it answers nothing.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        rig.app.state.combat_aar.ai_mode = AiMode::Byok;
        rig.app.state.combat_aar.ai_base_url =
            format!("http://{}/v1", silent.local_addr().unwrap());
        rig.app.state.combat_aar.ai_model = "m".into();
        rig.press();
        rig.app.drain_session_briefing();
        rig.settle();
        assert_eq!(rig.keys.reads(), 1, "an explicit, valid request reads it");
    }

    #[test]
    fn startup_navigation_and_window_toggles_send_nothing_before_generate() {
        let mut rig = self::rig();
        for view in [View::Skills, View::Settings, View::Assets, View::Dashboard] {
            rig.app.activate_view(view);
            rig.drain();
        }
        // The pilot opens the panel and tries each window, twice.
        for minutes in [20, 120, 60, 20, 60] {
            rig.app.state.session_briefing.choose_window(minutes);
            let digest = rig.digest();
            assert_eq!(digest.window_minutes, minutes);
            assert!(!digest.actions.is_empty(), "the digest is complete offline");
            rig.drain();
        }
        rig.app
            .state
            .session_briefing
            .choose_pilots([SOL, VALE].into());
        rig.digest();
        rig.drain();
        let b = &rig.app.state.session_briefing;
        assert!(!b.in_flight && b.briefing.is_none() && b.error.is_none());
        assert_eq!(b.transmission, Transmission::NotSent);
        assert_eq!(rig.wire.calls(), 0, "no request before the click");
        assert_eq!(rig.keys.reads(), 0, "no key read before the click");
        assert_eq!(rig.alive(), 0, "no task was spawned");

        // The click is the one thing that sends.
        let answer = rig.grounded();
        rig.wire.answer(answer);
        rig.click();
        assert!(rig.app.state.session_briefing.in_flight);
        assert_eq!(rig.wire.calls(), 0, "the request runs off the frame");
        rig.land();
        assert_eq!(rig.wire.calls(), 1);
        assert_eq!(rig.keys.reads(), 1, "one key read for one request");
        let b = &rig.app.state.session_briefing;
        assert!(!b.in_flight && b.error.is_none() && b.rejections.is_empty());
        assert!(b.cancel.is_none() && b.task.is_none());
        let briefing = b.briefing.as_ref().expect("the grounded answer landed");
        assert_eq!(briefing.focus, FocusCode::ClocksFirst);
        assert_eq!(briefing.bullets[0].reason, ReasonCode::ClockInWindow);
        assert_eq!(briefing.model_id, "test-model");
        assert_eq!(Some(&briefing.digest_sha256), b.digest_sha256.as_ref());
        // Frames after the landing send nothing more.
        rig.drain();
        rig.app.drain_requests();
        assert_eq!(rig.wire.calls(), 1);
    }

    #[test]
    fn a_second_click_while_one_request_is_out_sends_nothing_more() {
        let mut rig = self::rig();
        rig.click();
        let generation = rig.app.state.session_briefing.generation;
        rig.click();
        rig.click();
        assert_eq!(rig.app.state.session_briefing.generation, generation);
        rig.land();
        assert_eq!(rig.wire.calls(), 1);
        assert!(rig.app.state.session_briefing.briefing.is_some());
    }

    #[test]
    fn invented_answer_is_withheld_and_the_digest_stays_as_it_was() {
        let mut rig = self::rig();
        let before = rig.digest();
        let first = before.actions[0].clone();
        rig.wire.answer(
            serde_json::json!({
                "focus": "clocks_first",
                "bullets": [
                    {"action_key": first.key,
                     "reason": "Finish in one hour at the secret citadel.",
                     "due_utc": "2026-12-15T23:59:00Z", "minutes": null,
                     "training_minutes": null, "isk": 5_000_000, "shortage_units": null},
                    {"action_key": "A99", "reason": "clock_in_window", "due_utc": null,
                     "minutes": null, "training_minutes": null, "isk": null,
                     "shortage_units": null},
                ],
            })
            .to_string(),
        );
        rig.click();
        rig.land();
        let b = &rig.app.state.session_briefing;
        assert!(b.briefing.is_none() && !b.in_flight && b.error.is_none());
        let label = format!("{} ({})", first.key, first.title());
        assert_eq!(
            b.rejections,
            vec![
                format!("{label}: the time does not match the digest."),
                format!("{label}: the ISK figure does not match the digest."),
                format!("{label}: the reason is not one of the allowed codes."),
                "Bullet 2 cites an action that is not in the digest.".to_string(),
            ]
        );
        assert!(b
            .rejections
            .iter()
            .all(|r| !r.contains("citadel") && !r.contains("one hour")));
        assert_eq!(b.transmission, Transmission::Withheld);
        assert_eq!(b.digest.as_ref(), Some(&before), "the cards are untouched");
        assert_eq!(b.digest_sha256, Some(before.sha256_hex()));
        // A fresh click replaces the refusal.
        let answer = rig.grounded();
        rig.wire.answer(answer);
        rig.click();
        assert!(rig.app.state.session_briefing.rejections.is_empty());
        rig.land();
        assert!(rig.app.state.session_briefing.briefing.is_some());
    }

    type Change = fn(&mut MimirApp);

    /// What invalidates a briefing the moment it happens.
    fn switches() -> [(&'static str, Change); 6] {
        [
            ("pilot switch", |app| app.state.set_active_character(VALE)),
            ("removing the pilot", |app| app.state.remove_character(SOL)),
            ("removing another pilot", |app| {
                app.state.remove_character(VALE)
            }),
            ("entering demo mode", |app| {
                assert!(app.state.set_demo_mode(true))
            }),
            ("another window", |app| {
                app.state.session_briefing.choose_window(120)
            }),
            ("another choice of pilots", |app| {
                app.state.session_briefing.choose_pilots([VALE].into())
            }),
        ]
    }

    /// A request that is queued but has not run yet is stopped by
    /// the change itself. It never reads the key and never sends.
    #[test]
    fn a_queued_request_reads_no_key_and_sends_nothing_after_a_switch() {
        for (name, change) in switches() {
            let mut rig = self::rig();
            rig.click();
            let b = &rig.app.state.session_briefing;
            assert!(b.in_flight && b.cancel.is_some() && b.task.is_some());
            let cancel = b.cancel.clone().unwrap();
            assert_eq!(
                (rig.wire.calls(), rig.keys.reads()),
                (0, 0),
                "the worker has not been polled yet"
            );
            change(&mut rig.app);
            assert!(cancel.is_cancelled(), "{name}: the request was not stopped");
            let b = &rig.app.state.session_briefing;
            assert!(!b.in_flight && b.cancel.is_none() && b.task.is_none());
            // Now the worker gets its turn, many times over.
            rig.land();
            rig.land();
            assert_eq!(rig.keys.reads(), 0, "{name}: the key was read");
            assert_eq!(rig.wire.calls(), 0, "{name}: a request was sent");
            assert_eq!(rig.alive(), 0, "{name}: the task is still alive");
            let b = &rig.app.state.session_briefing;
            assert!(b.briefing.is_none() && b.rejections.is_empty(), "{name}");
        }
        // Control: left alone, the same queued request does both.
        let mut rig = self::rig();
        rig.click();
        rig.land();
        assert_eq!((rig.keys.reads(), rig.wire.calls()), (1, 1));
        assert!(rig.app.state.session_briefing.briefing.is_some());
    }

    /// A request that is already inside the transport is cut off,
    /// and the answer it would have brought is never shown.
    #[test]
    fn a_dispatched_request_is_cut_off_by_a_switch() {
        for (name, change) in switches() {
            let mut rig = self::rig();
            rig.wire.hold.store(true, Ordering::SeqCst);
            rig.click();
            rig.settle();
            assert_eq!(rig.wire.calls(), 1, "{name}: waiting on the endpoint");
            assert_eq!((rig.wire.abandoned(), rig.alive()), (0, 1));
            change(&mut rig.app);
            rig.settle();
            assert_eq!(rig.wire.abandoned(), 1, "{name}: the call was left running");
            assert_eq!(rig.alive(), 0, "{name}");
            // The endpoint answers at last. Nobody is listening.
            rig.wire.release.notify_one();
            rig.land();
            let b = &rig.app.state.session_briefing;
            assert!(b.briefing.is_none() && !b.in_flight, "{name}");
            assert_eq!(rig.wire.calls(), 1, "{name}");
        }
        // Control: with no switch the held call is released and lands.
        let mut rig = self::rig();
        rig.wire.hold.store(true, Ordering::SeqCst);
        rig.click();
        rig.settle();
        rig.wire.release.notify_one();
        rig.land();
        assert_eq!(rig.wire.abandoned(), 0);
        assert!(rig.app.state.session_briefing.briefing.is_some());
    }

    /// An answer that had already come back, and only waits to be
    /// landed, is discarded when anything changed in between.
    #[test]
    fn an_answer_already_on_its_way_is_discarded_after_a_change() {
        let mut changes = switches().to_vec();
        // Time alone moves the digest too: the job falls due.
        changes.push(("a clock falling due", |app| {
            app.state.scout.clock = Some(NOW + 301)
        }));
        for (name, change) in changes {
            let mut rig = self::rig();
            rig.click();
            rig.settle();
            assert_eq!(rig.wire.calls(), 1, "{name}: the request did finish");
            change(&mut rig.app);
            rig.app.drain_requests();
            let b = &rig.app.state.session_briefing;
            assert!(b.briefing.is_none(), "{name}: a stale answer landed");
            assert!(b.rejections.is_empty() && !b.in_flight, "{name}");
            assert_ne!(b.transmission, Transmission::Verified, "{name}");
        }
        // Control: with no change the same answer lands.
        let mut rig = self::rig();
        rig.click();
        rig.settle();
        rig.app.drain_requests();
        assert!(rig.app.state.session_briefing.briefing.is_some());
    }

    /// The click carries the hash of the digest the pilot saw. If
    /// the facts moved before the request was built, nothing is
    /// sent until the pilot has seen the new digest and clicked
    /// again.
    #[test]
    fn a_click_sends_only_the_digest_it_was_made_on() {
        // Only the briefing's own message is landed in this test: a
        // whole frame would also start the app's access recovery
        // for the revoked source, which is not what is judged here.
        let quiet = |rig: &mut Rig, what: &str| {
            rig.land_briefing_only();
            let b = &rig.app.state.session_briefing;
            assert!(!b.in_flight && b.briefing.is_none(), "{what}");
            assert_eq!(b.error.as_deref(), Some(RECONFIRM), "{what}");
            assert_eq!(b.transmission, Transmission::NotSent, "{what}");
            assert!(b.generate_requested.is_none(), "{what}: the click is spent");
            assert_eq!(
                (rig.wire.calls(), rig.keys.reads(), rig.alive()),
                (0, 0, 0),
                "{what}"
            );
        };

        // Job access is revoked between the click and the drain.
        // The reminder ledger still holds the job's clock.
        let mut rig = self::rig();
        rig.press();
        rig.cover(Source::Jobs, Status::Revoked);
        assert!(rig.app.state.deadlines.pilots[&SOL]
            .entries
            .contains_key("job:7654321"));
        rig.drain();
        quiet(&mut rig, "revoked");
        assert_eq!(rig.clocks(), [ActionKind::SkillFinish]);
        // More frames do not send it either.
        rig.drain();
        rig.drain();
        quiet(&mut rig, "revoked, later frames");
        // The pilot looks again and confirms: the new digest goes.
        let answer = rig.grounded();
        rig.wire.answer(answer);
        rig.click();
        rig.land_briefing_only();
        assert_eq!((rig.wire.calls(), rig.keys.reads()), (1, 1));
        let body = rig.wire.bodies.lock().unwrap()[0].clone();
        assert!(body.contains("Skill finish") && !body.contains("Industry job\""));
        assert!(rig.app.state.session_briefing.briefing.is_some());

        // The digest changes for another reason: the job falls due.
        let mut rig = self::rig();
        rig.press();
        rig.app.state.scout.clock = Some(NOW + 301);
        rig.drain();
        quiet(&mut rig, "a clock fell due");
        let answer = rig.grounded();
        rig.wire.answer(answer);
        rig.click();
        rig.land_briefing_only();
        assert_eq!(rig.wire.calls(), 1);
        assert!(rig.app.state.session_briefing.briefing.is_some());

        // A hash that was never on screen sends nothing.
        let mut rig = self::rig();
        rig.digest();
        rig.app.state.session_briefing.generate_requested = Some("0".repeat(64));
        rig.drain();
        quiet(&mut rig, "a hash from nowhere");

        // Skill access is lost as well: no clock is left to send,
        // whatever else the digest still holds.
        let mut rig = self::rig();
        rig.cover(Source::Jobs, Status::MissingScope);
        rig.cover(Source::Skills, Status::Revoked);
        assert_eq!(rig.clocks(), []);
        rig.click();
        rig.land_briefing_only();
        for body in rig.wire.bodies.lock().unwrap().iter() {
            assert!(!body.contains("Industry job\"") && !body.contains("Skill finish\""));
        }
    }

    /// Within one frame the reminder ledger is brought up to date
    /// before a waiting click is spent. Here job access has been
    /// withdrawn in storage and the ledger has been told to look
    /// again, as it is when a revocation lands; the frame that
    /// follows must not send the clock the ledger is about to drop.
    #[test]
    fn a_frame_brings_reminders_up_to_date_before_it_spends_a_click() {
        use crate::app::deadlines::{Action as Reminder, Kind};
        use crate::esi::models::IndustryJob;
        let jobs = |status: Status| Record {
            owner: SOL,
            source: Source::Jobs,
            status,
            requested_at: NOW,
            completed_at: NOW,
            observed_at: matches!(status, Status::Complete).then_some(NOW),
            expires_at: Some(NOW + 600),
            retry_at: None,
            etag: None,
            pages: 1,
            expected: Some(1),
            count: 1,
        };
        // A rig whose job clock comes from storage, the way the
        // ledger really builds it, and whose endpoint is a socket
        // on this machine that this test owns.
        let build = || {
            let mut rig = self::rig();
            let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            rig.app.state.combat_aar.ai_base_url =
                format!("http://{}/v1", silent.local_addr().unwrap());
            {
                let conn = rig.db.lock().unwrap();
                for pilot in pilots() {
                    repositories::upsert_character(&conn, &pilot).unwrap();
                }
                repositories::set_token_meta(
                    &conn,
                    &TokenMetaRow {
                        character_id: SOL,
                        scopes: JOB_SCOPE.into(),
                        ..Default::default()
                    },
                )
                .unwrap();
                let due = chrono::DateTime::from_timestamp(NOW + 300, 0).unwrap();
                let payload = serde_json::to_string(&vec![IndustryJob {
                    job_id: 7_654_321,
                    status: "active".into(),
                    end_date: due.to_rfc3339(),
                    ..Default::default()
                }])
                .unwrap();
                coverage::save(&conn, &jobs(Status::Complete), Some(&payload)).unwrap();
            }
            rig.app.state.deadlines.pilots.clear();
            rig.app.state.deadlines.action = Some(Reminder::Toggle(SOL, Kind::Job, true));
            rig.frame();
            assert_eq!(
                rig.clocks(),
                [ActionKind::IndustryJob],
                "built from storage"
            );
            (rig, silent)
        };

        // Control: nothing changes, and the frame spends the click.
        let (mut rig, _silent) = build();
        rig.press();
        rig.frame();
        assert!(rig.app.state.session_briefing.in_flight);
        rig.settle();
        assert_eq!(rig.keys.reads(), 1, "the request was built and ran");

        // Job access is withdrawn before the frame.
        let (mut rig, _silent) = build();
        rig.press();
        coverage::save(&rig.db.lock().unwrap(), &jobs(Status::Revoked), None).unwrap();
        rig.app.state.deadlines.invalidate();
        rig.frame();
        rig.settle();
        let b = &rig.app.state.session_briefing;
        assert!(!b.in_flight && b.generate_requested.is_none());
        assert_eq!(b.error.as_deref(), Some(RECONFIRM));
        assert_eq!(
            rig.keys.reads(),
            0,
            "the withdrawn clock was about to be sent"
        );
        assert_eq!(rig.alive(), 0);
        assert_eq!(rig.clocks(), []);
    }

    #[test]
    fn landing_needs_the_generation_the_digest_hash_a_request_and_live_mode() {
        let mut rig = self::rig();
        let digest = rig.digest();
        let hash = digest.sha256_hex();
        let answer = || {
            Ok(Briefing {
                focus: FocusCode::ClocksFirst,
                bullets: Vec::new(),
                digest_sha256: digest.sha256_hex(),
                model_id: "test-model".into(),
            })
        };
        let arm = |app: &mut MimirApp| {
            let b = &mut app.state.session_briefing;
            b.briefing = None;
            b.error = None;
            b.in_flight = true;
            b.request_sha256 = Some(hash.clone());
            b.generation
        };

        let generation = arm(&mut rig.app);
        rig.app
            .land_session_briefing(generation + 1, hash.clone(), Some(true), answer());
        assert!(
            rig.app.state.session_briefing.briefing.is_none(),
            "generation"
        );
        rig.app
            .land_session_briefing(generation, "0".repeat(64), Some(true), answer());
        assert!(rig.app.state.session_briefing.briefing.is_none(), "hash");
        assert!(rig.app.state.session_briefing.in_flight, "still waiting");

        // An answer for a request that was sent for other facts.
        rig.app.state.session_briefing.request_sha256 = Some("f".repeat(64));
        rig.app
            .land_session_briefing(generation, hash.clone(), Some(true), answer());
        assert!(rig.app.state.session_briefing.briefing.is_none(), "request");

        // The same answer, self-consistent with that other request:
        // only the digest the facts compile to now can refuse it.
        let mut elsewhere = answer().unwrap();
        elsewhere.digest_sha256 = "f".repeat(64);
        rig.app
            .land_session_briefing(generation, "f".repeat(64), Some(true), Ok(elsewhere));
        let b = &rig.app.state.session_briefing;
        assert!(b.briefing.is_none() && b.error.is_none(), "live digest");
        assert!(
            b.in_flight,
            "an answer for other facts is ignored, not landed"
        );
        // An answer that does not land teaches nothing about the key.
        assert!(!rig.app.state.combat_aar.ai_key_checked);

        let generation = arm(&mut rig.app);
        rig.app.state.session_briefing.in_flight = false;
        rig.app
            .land_session_briefing(generation, hash.clone(), None, answer());
        assert!(
            rig.app.state.session_briefing.briefing.is_none(),
            "not waiting"
        );

        // An answer validated against another digest is not shown.
        let generation = arm(&mut rig.app);
        let mut other = answer().unwrap();
        other.digest_sha256 = "e".repeat(64);
        rig.app
            .land_session_briefing(generation, hash.clone(), None, Ok(other));
        let b = &rig.app.state.session_briefing;
        assert!(b.briefing.is_none() && b.error.is_some() && !b.in_flight);
        assert_eq!(b.transmission, Transmission::Failed);

        // A provider failure is shown as an error, not as reasons.
        let generation = arm(&mut rig.app);
        rig.app.land_session_briefing(
            generation,
            hash.clone(),
            None,
            Err(BriefingError::Provider(AiError::TimedOut)),
        );
        let b = &rig.app.state.session_briefing;
        assert!(b.error.is_some() && b.rejections.is_empty() && b.briefing.is_none());
        assert_eq!(b.transmission, Transmission::Failed);

        // Control: everything matching lands.
        let generation = arm(&mut rig.app);
        rig.app
            .land_session_briefing(generation, hash, None, answer());
        let b = &rig.app.state.session_briefing;
        assert!(b.briefing.is_some() && !b.in_flight && b.request_sha256.is_none());
        assert_eq!(b.transmission, Transmission::Verified);
    }

    /// With nobody linked the digest reads the same in demo and live
    /// mode, so the hash and the generation cannot tell the two
    /// apart. Only the mode check keeps a live answer out of demo.
    #[test]
    fn a_live_answer_never_lands_in_demo_mode_even_when_the_digest_matches() {
        let mut rig = self::rig();
        rig.app.state.characters.clear();
        rig.app.state.active_character_id = None;
        let hash = rig.digest().sha256_hex();
        let answer = || {
            Ok(Briefing {
                focus: FocusCode::ClocksFirst,
                bullets: Vec::new(),
                digest_sha256: hash.clone(),
                model_id: "test-model".into(),
            })
        };
        let b = &mut rig.app.state.session_briefing;
        b.in_flight = true;
        b.request_sha256 = Some(hash.clone());
        let generation = b.generation;

        rig.app.state.demo = true;
        assert_eq!(rig.digest().sha256_hex(), hash, "the same digest in demo");
        rig.app
            .land_session_briefing(generation, hash.clone(), Some(true), answer());
        let b = &rig.app.state.session_briefing;
        assert!(b.briefing.is_none() && b.error.is_none());
        assert_eq!(b.generation, generation, "nothing else fenced it");
        assert!(!rig.app.state.combat_aar.ai_key_checked);

        // Control: the same answer lands once the app is live again.
        rig.app.state.demo = false;
        rig.app
            .land_session_briefing(generation, hash.clone(), Some(true), answer());
        assert!(rig.app.state.session_briefing.briefing.is_some());
    }

    #[test]
    fn plaintext_remote_endpoint_is_refused_before_key_store_or_transport() {
        for (mode, url) in [
            (AiMode::Local, "http://192.168.1.20:1234/v1"),
            (AiMode::Byok, "http://api.example.com/v1"),
            (AiMode::Local, "http://localhost.example.com/v1"),
            (AiMode::Byok, "http://3232235796:1234/v1"),
            (AiMode::Byok, "http://2130706433/v1"),
            (AiMode::Byok, "http://localhost./v1"),
            (AiMode::Local, "http://homelab.lan./v1"),
        ] {
            let mut rig = self::rig();
            rig.app.state.combat_aar.ai_mode = mode;
            rig.app.state.combat_aar.ai_base_url = url.into();
            rig.click();
            rig.land();
            let b = &rig.app.state.session_briefing;
            assert!(b.briefing.is_none() && !b.in_flight, "{url}");
            assert!(b.error.is_some(), "{url}: the refusal is shown");
            assert_eq!(b.transmission, Transmission::Refused, "{url}");
            assert!(b.digest.as_ref().is_some_and(|d| !d.actions.is_empty()));
            assert_eq!(rig.wire.calls(), 0, "{url}: nothing was sent");
            assert_eq!(rig.keys.reads(), 0, "{url}: the key was not read");
        }
    }

    #[test]
    fn configure_request_opens_settings_and_sends_nothing() {
        let mut rig = self::rig();
        rig.app.activate_view(View::Dashboard);
        rig.app.state.session_briefing.configure_requested = true;
        rig.drain();
        assert_eq!(rig.app.state.view, View::Settings);
        assert!(!rig.app.state.session_briefing.configure_requested);
        assert_eq!((rig.wire.calls(), rig.keys.reads(), rig.alive()), (0, 0, 0));
    }

    #[test]
    fn demo_generate_answers_offline_without_key_store_transport_or_database() {
        let keys = Keys::default();
        let mut app =
            MimirApp::with_ai_secrets(true, Default::default(), None, None, Arc::new(keys.clone()));
        app.drain_requests();
        assert!(app.state.demo && app.backends.is_none() && app.runtime.is_none());
        let wire = Wire::default();
        app.state.session.open = true;
        app.state.session_briefing.open = true;
        for minutes in [20, 120, 60] {
            app.state.session_briefing.choose_window(minutes);
            app.refresh_session_briefing();
            app.drain_session_briefing_with(wire.clone(), keys.clone());
        }
        let digest = app.state.session_briefing.digest.clone().unwrap();
        assert!(
            !digest.actions.is_empty(),
            "the demo has something to brief"
        );
        assert!(app.state.session_briefing.briefing.is_none());
        assert_eq!(
            app.state.session_briefing.transmission,
            Transmission::NotSent
        );

        // The production drain, with the app's own key store.
        app.state.session_briefing.generate_requested =
            app.state.session_briefing.digest_sha256.clone();
        app.drain_session_briefing();
        let b = &app.state.session_briefing;
        let briefing = b.briefing.as_ref().expect("the demo answers at once");
        assert_eq!(briefing.model_id, DEMO_MODEL_ID);
        assert!(!briefing.bullets.is_empty() && !b.in_flight);
        assert_eq!(b.transmission, Transmission::Demo);
        assert!(b.cancel.is_none() && b.task.is_none());
        // Every claim the demo makes is one its action supports.
        for bullet in &briefing.bullets {
            let action = digest.action(&bullet.key).expect("a digest action");
            assert!(bullet.reason.applies(action), "{bullet:?} for {action:?}");
        }
        assert!(briefing
            .focus
            .applies(digest.action(&briefing.bullets[0].key).unwrap()));
        assert_eq!(b.digest.as_ref(), Some(&digest));
        assert_eq!((wire.calls(), keys.reads()), (0, 0));
        assert!(app.backends.is_none(), "demo opened no database");
        // A click on a digest that is no longer shown does nothing.
        app.state.session_briefing.choose_window(20);
        app.refresh_session_briefing();
        app.state.session_briefing.generate_requested = Some(digest.sha256_hex());
        app.drain_session_briefing();
        let b = &app.state.session_briefing;
        assert!(b.briefing.is_none());
        assert_eq!(b.error.as_deref(), Some(RECONFIRM));
        // Leaving demo mode takes the demo narrative with it.
        assert!(app.state.set_demo_mode(false));
        let b = &app.state.session_briefing;
        assert!(b.briefing.is_none() && b.digest.is_none() && !b.open);
        assert_eq!(keys.reads(), 0);
    }

    /// What the panel may say about what left this device follows
    /// the request through each of its states.
    #[test]
    fn transmission_state_follows_the_request() {
        let mut rig = self::rig();
        let state = |rig: &Rig| rig.app.state.session_briefing.transmission;
        assert_eq!(state(&rig), Transmission::NotSent);
        rig.click();
        assert_eq!(state(&rig), Transmission::Pending);
        rig.land();
        assert_eq!(state(&rig), Transmission::Verified);

        // A new request starts over; a refused answer was still sent.
        rig.wire
            .answer(r#"{"focus":"Nine jobs.","bullets":[]}"#.into());
        rig.click();
        assert_eq!(state(&rig), Transmission::Pending);
        rig.land();
        assert_eq!(state(&rig), Transmission::Withheld);
        assert!(!rig.app.state.session_briefing.rejections.is_empty());

        // An answer nobody can read was sent for as well.
        *rig.wire.answer.lock().unwrap() = "not an answer".into();
        rig.click();
        rig.land();
        assert_eq!(state(&rig), Transmission::Failed);
        assert_eq!(rig.wire.calls(), 3);

        // Refused on this device: nothing left.
        rig.app.state.combat_aar.ai_base_url = "http://api.example.com/v1".into();
        rig.click();
        assert_eq!(state(&rig), Transmission::Pending);
        rig.land();
        assert_eq!(state(&rig), Transmission::Refused);
        assert_eq!(rig.wire.calls(), 3);

        // Any change of the digest starts from nothing sent.
        rig.app.state.session_briefing.choose_window(120);
        assert_eq!(state(&rig), Transmission::NotSent);
    }

    /// The key's status is unknown until something the pilot asked
    /// for has looked. A briefing request is one such thing.
    #[test]
    fn key_status_is_learned_from_an_explicit_request_and_never_guessed() {
        let status = |rig: &Rig| {
            let aar = &rig.app.state.combat_aar;
            KeyStatus::from_flags(aar.ai_key_checked, aar.ai_key_present)
        };
        let usable = |rig: &Rig| {
            let aar = &rig.app.state.combat_aar;
            briefing_configured(aar.ai_mode, &aar.ai_base_url, &aar.ai_model, status(rig))
        };
        let mut rig = self::rig();
        assert_eq!(status(&rig), KeyStatus::Unknown);
        assert!(usable(&rig), "an unknown key may be tried");
        rig.click();
        assert_eq!(status(&rig), KeyStatus::Unknown, "not before it has run");
        rig.land();
        assert_eq!(status(&rig), KeyStatus::Present);
        assert!(usable(&rig));
        assert_eq!(rig.keys.reads(), 1);

        // No key is saved: the request finds that out, and says so.
        let mut rig = self::rig();
        rig.keys.held.store(false, Ordering::SeqCst);
        rig.click();
        rig.land();
        assert_eq!(status(&rig), KeyStatus::Absent);
        assert!(!usable(&rig), "a key known to be missing is not retried");
        let b = &rig.app.state.session_briefing;
        assert!(b.error.is_some() && b.briefing.is_none());
        assert_eq!(b.transmission, Transmission::Refused);
        assert_eq!((rig.keys.reads(), rig.wire.calls()), (1, 0));

        // A request on the local route looks for no key.
        let mut rig = self::rig();
        rig.app.state.combat_aar.ai_mode = AiMode::Local;
        rig.app.state.combat_aar.ai_base_url = "http://localhost:11434/v1".into();
        rig.click();
        rig.land();
        assert!(rig.app.state.session_briefing.briefing.is_some());
        assert_eq!(status(&rig), KeyStatus::Unknown);
        assert_eq!(rig.keys.reads(), 0);

        // Saving or removing a key in Settings reports its status.
        rig.app.tx.send(BackendMsg::AarKeyUpdated {
            present: false,
            error: None,
        });
        rig.app.drain_requests();
        assert_eq!(status(&rig), KeyStatus::Absent);
    }

    #[test]
    fn key_and_private_fields_reach_no_request_body_log_line_or_sqlite_row() {
        let mut rig = self::rig();
        {
            let conn = rig.db.lock().unwrap();
            for pilot in &rig.app.state.characters {
                repositories::upsert_character(&conn, pilot).unwrap();
                repositories::set_token_meta(
                    &conn,
                    &TokenMetaRow {
                        character_id: pilot.character_id,
                        scopes: SCOPES.into(),
                        ..Default::default()
                    },
                )
                .unwrap();
            }
        }
        let before = dump(&rig.db.lock().unwrap());
        assert!(before.contains(SCOPES) && before.contains("Sol"));

        let logs = logs_of(|| {
            rig.app.refresh_session_briefing();
            rig.click();
            rig.land_briefing_only();
            assert!(rig.app.state.session_briefing.briefing.is_some());
            // A refused answer is logged too.
            rig.wire
                .answer(r#"{"focus":"Nine jobs.","bullets":[]}"#.into());
            rig.click();
            rig.land_briefing_only();
        });
        assert_eq!(rig.wire.calls(), 2);
        assert!(!rig.app.state.session_briefing.rejections.is_empty());
        assert!(logs.contains("[AI] session briefing spawned from explicit action"));

        // What was sent: allowlisted digest fields and nothing else.
        let bodies = rig.wire.bodies.lock().unwrap().clone();
        for body in &bodies {
            assert!(body.contains("Sol") && body.contains("Industry job"));
            for forbidden in [
                KEY,
                SCOPES,
                "Vale",
                "2100000002",
                "2100000001",
                "7654321",
                "job:",
                "skill:",
                "character_id",
                "token",
                "tokens.json",
                "vardis.db",
            ] {
                assert!(!body.contains(forbidden), "{forbidden} was sent");
            }
        }
        // What was logged: the key, the endpoint and the model's
        // words appear on no line at all. The briefing's own lines
        // also name no pilot and carry no identifier. (Other parts
        // of the frame log their own lines; those are not judged
        // here.)
        for forbidden in [KEY, "api.example.com", SCOPES, "Nine jobs"] {
            assert!(!logs.contains(forbidden), "{forbidden} was logged");
        }
        let own: Vec<&str> = logs.lines().filter(|line| line.contains("[AI]")).collect();
        assert!(own.len() >= 4, "the briefing logs its steps: {own:?}");
        for line in own {
            for forbidden in ["Sol", "Vale", "2100000002", "2100000001", "7654321", "job:"] {
                assert!(!line.contains(forbidden), "{forbidden} in {line}");
            }
        }
        // What was stored: nothing. No row changed, and no file in
        // the data folder holds the key or the model's words.
        let after = dump(&rig.db.lock().unwrap());
        assert_eq!(after, before, "a briefing wrote to SQLite");
        for entry in std::fs::read_dir(rig._dir.path()).unwrap() {
            let path = entry.unwrap().path();
            if !path.is_file() {
                continue;
            }
            let bytes = std::fs::read(&path).unwrap();
            let text = String::from_utf8_lossy(&bytes);
            for forbidden in [KEY, "Nine jobs", "api.example.com"] {
                assert!(!text.contains(forbidden), "{forbidden} in {path:?}");
            }
        }
    }
}
