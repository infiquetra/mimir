//! Session briefing requests (#712).
//!
//! The digest is compiled from state already in memory and costs
//! no request. The only path to a model starts at the pilot's
//! "Generate briefing" click: the view sets `generate_requested`,
//! this drain spawns one request, and its answer lands only while
//! the generation and the digest hash both still match. Demo mode
//! answers in memory and builds neither a transport nor a key
//! store call.

use super::{BackendMsg, MimirApp};
use crate::ai::session_briefing::{self as brief, Briefing, BriefingError};
use crate::ai::{AiConfig, ChatTransport, SecretStore};
use crate::app::{session, state::View};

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
        self.drain_session_briefing_with(
            crate::ai::ReqwestTransport,
            crate::ai::KeyringSecretStore,
        );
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
        if !std::mem::take(&mut self.state.session_briefing.generate_requested) {
            return;
        }
        if self.state.session_briefing.in_flight {
            tracing::debug!("[AI] session briefing already in flight; extra request dropped");
            return;
        }
        // The request is built from the facts as they are now, not
        // as they were last painted.
        self.refresh_session_briefing();
        let b = &mut self.state.session_briefing;
        let (Some(digest), Some(hash)) = (b.digest.clone(), b.digest_sha256.clone()) else {
            return;
        };
        b.briefing = None;
        b.rejections.clear();
        b.error = None;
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
        b.request_sha256 = Some(hash.clone());
        let generation = b.generation;
        let tx = self.tx.clone();
        tracing::info!(
            "[AI] session briefing spawned from explicit action actions={}",
            digest.actions.len()
        );
        runtime.spawn(async move {
            let outcome = brief::generate_briefing(&config, &transport, &secrets, &digest).await;
            tx.send(BackendMsg::SessionBriefingFinished {
                generation,
                digest_sha256: hash,
                outcome,
            });
        });
    }

    /// Accept an answer only while it still belongs: same mode,
    /// same generation, and the digest it was checked against is
    /// the digest the facts compile to now.
    pub(super) fn land_session_briefing(
        &mut self,
        generation: u64,
        digest_sha256: String,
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::session_briefing::{SessionDigest, DEMO_MODEL_ID};
    use crate::ai::{AiError, AiMode, ChatRequest};
    use crate::app::shell::Backends;
    use crate::auth::token_store::TokenStore;
    use crate::portraits::PortraitService;
    use crate::storage::{
        db,
        repositories::{self, CharacterRow, TokenMetaRow},
    };
    use crate::EsiClient;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    const SOL: i64 = 2_100_000_002;
    const VALE: i64 = 2_100_000_001;
    const NOW: i64 = 1_797_364_800;
    const KEY: &str = "briefing-test-bearer-not-a-secret";
    const ENDPOINT: &str = "https://api.example.com/v1";
    const SCOPES: &str = "esi-sentinel-scope.read_everything.v1";
    const SUMMARY: &str = "Collect the finished job before anything else.";

    /// Local transport double. It counts calls, keeps each body,
    /// and answers with whatever the test last told it to.
    #[derive(Clone, Default)]
    struct Wire {
        calls: Arc<AtomicUsize>,
        bodies: Arc<Mutex<Vec<String>>>,
        answer: Arc<Mutex<String>>,
    }

    impl Wire {
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
        fn answer(&self, payload: String) {
            *self.answer.lock().unwrap() =
                serde_json::json!({ "choices": [{ "message": { "content": payload } }] })
                    .to_string();
        }
    }

    impl ChatTransport for Wire {
        async fn post_chat(&self, request: ChatRequest) -> Result<String, AiError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.bodies.lock().unwrap().push(request.body_json);
            Ok(self.answer.lock().unwrap().clone())
        }
    }

    /// Local key store double: counts every access of any kind.
    #[derive(Clone, Default)]
    struct Keys(Arc<AtomicUsize>);

    impl Keys {
        fn reads(&self) -> usize {
            self.0.load(Ordering::SeqCst)
        }
    }

    impl SecretStore for Keys {
        fn has_key(&self) -> bool {
            self.0.fetch_add(1, Ordering::SeqCst);
            true
        }
        fn get_key(&self) -> Option<String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Some(KEY.to_string())
        }
        fn set_key(&self, _: &str) -> Result<(), String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err("read-only double".to_string())
        }
        fn delete_key(&self) -> Result<(), String> {
            self.0.fetch_add(1, Ordering::SeqCst);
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

        fn click(&mut self) {
            self.app.state.session_briefing.generate_requested = true;
            self.drain();
        }

        /// Let the spawned request run to its end.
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
                    outcome,
                } = message
                {
                    self.app
                        .land_session_briefing(generation, digest_sha256, outcome);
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
                "summary": SUMMARY,
                "bullets": [{
                    "action_key": first.key,
                    "rationale": "It is the only clock inside the window.",
                    "due_utc": first.due_utc(),
                    "minutes": first.minutes,
                    "isk": first.isk,
                    "shortage_units": first.shortage_units,
                }],
            })
            .to_string()
        }
    }

    /// A live app on a database in a temporary folder, with two
    /// linked pilots, Sol active, one of Sol's industry jobs due in
    /// five minutes, and a bring-your-own-key route configured.
    /// The ESI client resolves no host, so nothing else can leave.
    fn rig() -> Rig {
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
        let backends = Backends {
            esi: Arc::new(EsiClient::with_http(
                http,
                "https://briefing.invalid/".into(),
            )),
            db: Arc::new(Mutex::new(db::open_db(&path.join("vardis.db")).unwrap())),
            token_store: Arc::new(TokenStore::file_only(path.join("tokens.json"))),
            jwt_verifier: None,
            portraits: Arc::new(PortraitService::new(path.to_owned())),
        };
        let db = backends.db.clone();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut app = MimirApp::new(false, Default::default(), Some(rt), Some(backends));
        assert!(app.state.characters.is_empty(), "the database starts empty");
        // Startup: one frame's worth of drains with nobody signed in.
        app.drain_requests();
        let b = &app.state.session_briefing;
        assert!(!b.in_flight && b.generation == 0 && b.briefing.is_none());

        app.state.scout.clock = Some(NOW);
        for (id, name) in [(VALE, "Vale"), (SOL, "Sol")] {
            app.state.characters.push(CharacterRow {
                character_id: id,
                name: name.into(),
                ..Default::default()
            });
        }
        app.state.active_character_id = Some(SOL);
        app.state.deadlines.pilots.insert(
            SOL,
            serde_json::from_value(serde_json::json!({
                "enabled": ["Job"],
                "entries": {"job:7654321": {
                    "kind": "Job", "at": NOW + 300, "observed": null, "phase": "Pending",
                    "cancelled": false, "sequence": 0, "attempt": 0
                }},
                "namespace": "n", "grant": 0
            }))
            .unwrap(),
        );
        app.state.combat_aar.ai_mode = AiMode::Byok;
        app.state.combat_aar.ai_base_url = ENDPOINT.into();
        app.state.combat_aar.ai_model = "test-model".into();
        app.state.combat_aar.ai_key_present = true;
        app.state.session.open = true;
        app.state.session_briefing.open = true;
        let mut rig = Rig {
            app,
            wire: Wire::default(),
            keys: Keys::default(),
            db,
            _dir: dir,
        };
        let answer = rig.grounded();
        rig.wire.answer(answer);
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

    #[test]
    fn startup_navigation_and_window_toggles_send_nothing_before_generate() {
        let mut rig = rig();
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
        let briefing = b.briefing.as_ref().expect("the grounded answer landed");
        assert_eq!(briefing.summary, SUMMARY);
        assert_eq!(briefing.model_id, "test-model");
        assert_eq!(Some(&briefing.digest_sha256), b.digest_sha256.as_ref());
        // Frames after the landing send nothing more.
        rig.drain();
        rig.app.drain_requests();
        assert_eq!(rig.wire.calls(), 1);
    }

    #[test]
    fn a_second_click_while_one_request_is_out_sends_nothing_more() {
        let mut rig = rig();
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
    fn hallucinated_answer_is_withheld_and_the_digest_stays_as_it_was() {
        let mut rig = rig();
        let before = rig.digest();
        let first = before.actions[0].clone();
        rig.wire.answer(
            serde_json::json!({
                "summary": "Refuel the secret citadel now.",
                "bullets": [
                    {"action_key": "A99", "rationale": "Invented.", "due_utc": null,
                     "minutes": null, "isk": null, "shortage_units": null},
                    {"action_key": first.key, "rationale": "Wrong clock.",
                     "due_utc": "2026-12-15T23:59:00Z", "minutes": null,
                     "isk": 5_000_000, "shortage_units": null},
                ],
            })
            .to_string(),
        );
        rig.click();
        rig.land();
        let b = &rig.app.state.session_briefing;
        assert!(b.briefing.is_none() && !b.in_flight && b.error.is_none());
        assert_eq!(
            b.rejections,
            vec![
                "Bullet 1 cites an action that is not in the digest.".to_string(),
                format!(
                    "{} ({}): the time does not match the digest.",
                    first.key,
                    first.title()
                ),
                format!(
                    "{} ({}): the ISK figure does not match the digest.",
                    first.key,
                    first.title()
                ),
            ]
        );
        assert!(b.rejections.iter().all(|r| !r.contains("citadel")));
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

    #[test]
    fn a_change_while_the_request_is_out_drops_its_answer() {
        type Change = fn(&mut MimirApp);
        let changes: [(&str, Change); 6] = [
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
            ("a clock falling due", |app| {
                app.state.scout.clock = Some(NOW + 301)
            }),
        ];
        for (name, change) in changes {
            let mut rig = rig();
            rig.click();
            assert!(rig.app.state.session_briefing.in_flight, "{name}");
            change(&mut rig.app);
            rig.land();
            assert_eq!(rig.wire.calls(), 1, "{name}: the request did finish");
            let b = &rig.app.state.session_briefing;
            assert!(b.briefing.is_none(), "{name}: a stale answer landed");
            assert!(b.rejections.is_empty() && !b.in_flight, "{name}");
        }
        // Control: with no change the same answer lands.
        let mut rig = rig();
        rig.click();
        rig.land();
        assert!(rig.app.state.session_briefing.briefing.is_some());
    }

    #[test]
    fn landing_needs_the_generation_the_digest_hash_a_request_and_live_mode() {
        let mut rig = rig();
        let digest = rig.digest();
        let hash = digest.sha256_hex();
        let answer = || {
            Ok(Briefing {
                summary: SUMMARY.into(),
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
            .land_session_briefing(generation + 1, hash.clone(), answer());
        assert!(
            rig.app.state.session_briefing.briefing.is_none(),
            "generation"
        );
        rig.app
            .land_session_briefing(generation, "0".repeat(64), answer());
        assert!(rig.app.state.session_briefing.briefing.is_none(), "hash");
        assert!(rig.app.state.session_briefing.in_flight, "still waiting");

        // An answer for a request that was sent for other facts.
        rig.app.state.session_briefing.request_sha256 = Some("f".repeat(64));
        rig.app
            .land_session_briefing(generation, hash.clone(), answer());
        assert!(rig.app.state.session_briefing.briefing.is_none(), "request");

        // The same answer, self-consistent with that other request:
        // only the digest the facts compile to now can refuse it.
        let mut elsewhere = answer().unwrap();
        elsewhere.digest_sha256 = "f".repeat(64);
        rig.app
            .land_session_briefing(generation, "f".repeat(64), Ok(elsewhere));
        let b = &rig.app.state.session_briefing;
        assert!(b.briefing.is_none() && b.error.is_none(), "live digest");
        assert!(
            b.in_flight,
            "an answer for other facts is ignored, not landed"
        );

        let generation = arm(&mut rig.app);
        rig.app.state.session_briefing.in_flight = false;
        rig.app
            .land_session_briefing(generation, hash.clone(), answer());
        assert!(
            rig.app.state.session_briefing.briefing.is_none(),
            "not waiting"
        );

        // An answer validated against another digest is not shown.
        let generation = arm(&mut rig.app);
        let mut other = answer().unwrap();
        other.digest_sha256 = "e".repeat(64);
        rig.app
            .land_session_briefing(generation, hash.clone(), Ok(other));
        let b = &rig.app.state.session_briefing;
        assert!(b.briefing.is_none() && b.error.is_some() && !b.in_flight);

        // A provider failure is shown as an error, not as reasons.
        let generation = arm(&mut rig.app);
        rig.app.land_session_briefing(
            generation,
            hash.clone(),
            Err(BriefingError::Provider(AiError::TimedOut)),
        );
        let b = &rig.app.state.session_briefing;
        assert!(b.error.is_some() && b.rejections.is_empty() && b.briefing.is_none());

        // Control: everything matching lands.
        let generation = arm(&mut rig.app);
        rig.app.land_session_briefing(generation, hash, answer());
        let b = &rig.app.state.session_briefing;
        assert!(b.briefing.is_some() && !b.in_flight && b.request_sha256.is_none());
    }

    /// With nobody linked the digest reads the same in demo and live
    /// mode, so the hash and the generation cannot tell the two
    /// apart. Only the mode check keeps a live answer out of demo.
    #[test]
    fn a_live_answer_never_lands_in_demo_mode_even_when_the_digest_matches() {
        let mut rig = rig();
        rig.app.state.characters.clear();
        rig.app.state.active_character_id = None;
        let hash = rig.digest().sha256_hex();
        let answer = || {
            Ok(Briefing {
                summary: SUMMARY.into(),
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
            .land_session_briefing(generation, hash.clone(), answer());
        let b = &rig.app.state.session_briefing;
        assert!(b.briefing.is_none() && b.error.is_none());
        assert_eq!(b.generation, generation, "nothing else fenced it");

        // Control: the same answer lands once the app is live again.
        rig.app.state.demo = false;
        rig.app
            .land_session_briefing(generation, hash.clone(), answer());
        assert!(rig.app.state.session_briefing.briefing.is_some());
    }

    #[test]
    fn plaintext_remote_endpoint_is_refused_before_key_store_or_transport() {
        for (mode, url) in [
            (AiMode::Local, "http://192.168.1.20:1234/v1"),
            (AiMode::Byok, "http://api.example.com/v1"),
            (AiMode::Local, "http://localhost.example.com/v1"),
        ] {
            let mut rig = rig();
            rig.app.state.combat_aar.ai_mode = mode;
            rig.app.state.combat_aar.ai_base_url = url.into();
            rig.click();
            rig.land();
            let b = &rig.app.state.session_briefing;
            assert!(b.briefing.is_none() && !b.in_flight, "{url}");
            assert!(b.error.is_some(), "{url}: the refusal is shown");
            assert!(b.digest.as_ref().is_some_and(|d| !d.actions.is_empty()));
            assert_eq!(rig.wire.calls(), 0, "{url}: nothing was sent");
            assert_eq!(rig.keys.reads(), 0, "{url}: the key was not read");
        }
    }

    #[test]
    fn configure_request_opens_settings_and_sends_nothing() {
        let mut rig = rig();
        rig.app.activate_view(View::Dashboard);
        rig.app.state.session_briefing.configure_requested = true;
        rig.drain();
        assert_eq!(rig.app.state.view, View::Settings);
        assert!(!rig.app.state.session_briefing.configure_requested);
        assert_eq!((rig.wire.calls(), rig.keys.reads(), rig.alive()), (0, 0, 0));
    }

    #[test]
    fn demo_generate_answers_offline_without_key_store_transport_or_database() {
        let mut app = MimirApp::new(true, Default::default(), None, None);
        app.drain_requests();
        assert!(app.state.demo && app.backends.is_none() && app.runtime.is_none());
        let (wire, keys) = (Wire::default(), Keys::default());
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

        app.state.session_briefing.generate_requested = true;
        app.drain_session_briefing_with(wire.clone(), keys.clone());
        let b = &app.state.session_briefing;
        let briefing = b.briefing.as_ref().expect("the demo answers at once");
        assert_eq!(briefing.model_id, DEMO_MODEL_ID);
        assert!(!briefing.bullets.is_empty() && !b.in_flight);
        assert!(briefing
            .bullets
            .iter()
            .all(|bullet| digest.action(&bullet.key).is_some()));
        assert_eq!(b.digest.as_ref(), Some(&digest));
        assert_eq!((wire.calls(), keys.reads()), (0, 0));
        assert!(app.backends.is_none(), "demo opened no database");
        // Leaving demo mode takes the demo narrative with it.
        assert!(app.state.set_demo_mode(false));
        let b = &app.state.session_briefing;
        assert!(b.briefing.is_none() && b.digest.is_none() && !b.open);
    }

    #[test]
    fn key_and_private_fields_reach_no_request_body_log_line_or_sqlite_row() {
        let mut rig = rig();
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
                .answer(r#"{"summary":"Nine jobs.","bullets":[]}"#.into());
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
        for forbidden in [KEY, "api.example.com", SCOPES, SUMMARY, "Nine jobs"] {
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
            for forbidden in [KEY, SUMMARY, "Nine jobs", "api.example.com"] {
                assert!(!text.contains(forbidden), "{forbidden} in {path:?}");
            }
        }
    }
}
