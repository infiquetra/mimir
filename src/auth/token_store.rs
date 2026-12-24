//! Token storage: OS keyring primary, private JSON file fallback
//! (`0600` on Unix, encrypted for the current user on Windows). The token
//! newtypes redact in `Debug` so tokens can never reach a log line. Token
//! values are only written to the keyring entry or the fallback file; they
//! are never logged.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::auth::oauth::{expiry_for_verified, needs_refresh, JwtClaims, TokenResponse};
use crate::config::{now_unix, EveConfig};
use crate::error::{AppError, AppResult};

#[derive(Clone, Default, PartialEq, Eq)]
pub struct AccessToken(pub String);

impl AccessToken {
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AccessToken(<redacted>)")
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct RefreshToken(pub String);

impl RefreshToken {
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for RefreshToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RefreshToken(<redacted>)")
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct StoredTokens {
    pub character_id: i64,
    pub access: AccessToken,
    pub refresh: RefreshToken,
    pub expires_at_unix: i64,
}

/// Outcome of an atomic compare-and-save after an async OAuth token refresh.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshSaveResult {
    Saved,
    Deleted,
    Superseded(StoredTokens),
}

impl std::fmt::Debug for StoredTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredTokens")
            .field("character_id", &self.character_id)
            .field("access", &"<redacted>")
            .field("refresh", &"<redacted>")
            .field("expires_at_unix", &self.expires_at_unix)
            .finish()
    }
}

impl StoredTokens {
    /// Build stored tokens from a token response whose access token has
    /// already been signature-verified; expiry comes from the verified
    /// claims, never from an unverified re-parse.
    pub fn from_token_response(
        character_id: i64,
        response: &TokenResponse,
        claims: &JwtClaims,
    ) -> Self {
        tracing::debug!("[AUTH] building stored tokens from verified claims");
        Self {
            character_id,
            access: AccessToken(response.access_token.clone()),
            refresh: RefreshToken(response.refresh_token.clone()),
            expires_at_unix: expiry_for_verified(response, claims),
        }
    }

    /// Merge a refresh response whose access token has already been
    /// signature-verified: EVE rotates refresh tokens, but keep the
    /// old one if a response ever omits the field. Expiry comes from
    /// the verified claims.
    pub fn apply_refresh(&mut self, response: &TokenResponse, claims: &JwtClaims) {
        tracing::debug!("[AUTH] applying refreshed tokens");
        self.access = AccessToken(response.access_token.clone());
        if !response.refresh_token.is_empty() {
            self.refresh = RefreshToken(response.refresh_token.clone());
        }
        self.expires_at_unix = expiry_for_verified(response, claims);
    }

    pub fn needs_refresh_at(&self, now_unix_secs: i64) -> bool {
        self.access.is_empty() || needs_refresh(self.expires_at_unix, now_unix_secs)
    }

    pub fn needs_refresh_now(&self) -> bool {
        self.needs_refresh_at(now_unix())
    }
}

/// On-disk / keyring payload. Field names are explicit; values are secrets.
#[derive(Clone, Serialize, Deserialize)]
struct TokenPayload {
    access_token: String,
    refresh_token: String,
    expires_at_unix: i64,
}

impl From<&StoredTokens> for TokenPayload {
    fn from(t: &StoredTokens) -> Self {
        Self {
            access_token: t.access.0.clone(),
            refresh_token: t.refresh.0.clone(),
            expires_at_unix: t.expires_at_unix,
        }
    }
}

impl TokenPayload {
    fn into_stored(self, character_id: i64) -> StoredTokens {
        StoredTokens {
            character_id,
            access: AccessToken(self.access_token),
            refresh: RefreshToken(self.refresh_token),
            expires_at_unix: self.expires_at_unix,
        }
    }
}

pub struct TokenStore {
    pub fallback_path: PathBuf,
    legacy_fallback_path: Option<PathBuf>,
    use_keyring: bool,
    store_lock: Mutex<()>,
}

impl TokenStore {
    pub fn new(app_data_dir: PathBuf) -> Self {
        let fallback_path = app_data_dir.join(EveConfig::TOKEN_FILE_FILENAME);
        tracing::debug!(
            "[AUTH] TokenStore::new fallback={}",
            fallback_path.display()
        );
        Self {
            fallback_path,
            legacy_fallback_path: None,
            use_keyring: true,
            store_lock: Mutex::new(()),
        }
    }

    /// Store that skips the OS keyring (tests, headless hosts).
    pub fn file_only(fallback_path: PathBuf) -> Self {
        tracing::debug!(
            "[AUTH] TokenStore::file_only path={}",
            fallback_path.display()
        );
        Self {
            fallback_path,
            legacy_fallback_path: None,
            use_keyring: false,
            store_lock: Mutex::new(()),
        }
    }

    pub fn with_legacy_dir(mut self, dir: PathBuf) -> Self {
        let legacy = dir.join(EveConfig::TOKEN_FILE_FILENAME);
        if legacy != self.fallback_path {
            self.legacy_fallback_path = Some(legacy);
        }
        self
    }

    pub fn keyring_service() -> &'static str {
        EveConfig::KEYRING_SERVICE
    }

    fn keyring_user(character_id: i64) -> String {
        character_id.to_string()
    }

    pub fn save(&self, tokens: &StoredTokens) -> AppResult<()> {
        tracing::debug!("[AUTH] saving tokens");
        let _guard = self
            .store_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.save_locked(tokens)
    }

    fn save_locked(&self, tokens: &StoredTokens) -> AppResult<()> {
        let payload = TokenPayload::from(tokens);
        let id = tokens.character_id;
        let entry = self.entry(Self::keyring_service(), id);
        if let Some(entry) = &entry {
            if entry
                .set_password(&serde_json::to_string(&payload)?)
                .is_ok()
            {
                tracing::info!("[AUTH] tokens saved to Vardis keyring");
                // Do not remove the rollback copy during a save or refresh.
                let _ = Self::remove_from_file(&self.fallback_path, id, false);
                return Ok(());
            }
            tracing::warn!("[AUTH] keyring save failed, using file fallback");
        }
        let mut map = Self::read_file_map(&self.fallback_path, true)?;
        map.insert(id.to_string(), payload);
        write_token_map(&self.fallback_path, &map)?;
        tracing::info!("[AUTH] tokens saved to private Vardis fallback");
        if let Some(entry) = entry {
            // Purge a stale primary entry only after the rotation is durable.
            let _ = entry.delete_credential();
        }
        Ok(())
    }

    fn entry(&self, service: &str, character_id: i64) -> Option<std::sync::Arc<keyring::Entry>> {
        if !self.use_keyring {
            return None;
        }
        crate::auth::keyring_entry(service, &Self::keyring_user(character_id)).ok()
    }

    pub fn load(&self, character_id: i64) -> AppResult<Option<StoredTokens>> {
        tracing::debug!("[AUTH] loading tokens");
        let _guard = self
            .store_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.load_locked(character_id)
    }

    /// Persist a rotated token only if the character still holds the exact
    /// pre-refresh access and refresh tokens observed when refresh started.
    pub fn save_refreshed(
        &self,
        tokens: &StoredTokens,
        expected_access: &str,
        expected_refresh: &str,
    ) -> AppResult<RefreshSaveResult> {
        tracing::debug!("[AUTH] checking credentials before saving a refresh");
        let _guard = self
            .store_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        match self.load_locked(tokens.character_id)? {
            None => Ok(RefreshSaveResult::Deleted),
            Some(current)
                if current.access.as_str() == expected_access
                    && current.refresh.as_str() == expected_refresh =>
            {
                self.save_locked(tokens)?;
                Ok(RefreshSaveResult::Saved)
            }
            Some(current) => Ok(RefreshSaveResult::Superseded(current)),
        }
    }

    fn load_locked(&self, character_id: i64) -> AppResult<Option<StoredTokens>> {
        let primary = self.load_service(
            character_id,
            Self::keyring_service(),
            Some(&self.fallback_path),
        )?;
        if primary.is_some() {
            return Ok(primary);
        }
        tracing::debug!("[AUTH] checking legacy credentials");
        self.load_service(
            character_id,
            EveConfig::LEGACY_KEYRING_SERVICE,
            self.legacy_fallback_path.as_deref(),
        )
    }

    /// Compare expiry within one service only. An old login must never
    /// outrank a Vardis refresh, even if the old expiry is further out.
    fn load_service(
        &self,
        id: i64,
        service: &str,
        path: Option<&Path>,
    ) -> AppResult<Option<StoredTokens>> {
        let entry = self.entry(service, id);
        let keyring_tokens = entry
            .as_ref()
            .and_then(|e| e.get_password().ok())
            .and_then(|text| serde_json::from_str::<TokenPayload>(&text).ok())
            .map(|payload| payload.into_stored(id));
        let Some(path) = path else {
            return Ok(keyring_tokens);
        };
        let file_tokens = match Self::read_file_map(path, true) {
            Ok(mut map) => map.remove(&id.to_string()).map(|p| p.into_stored(id)),
            Err(_) if keyring_tokens.is_some() => {
                tracing::warn!("[AUTH] ignoring unreadable fallback while keyring succeeded");
                None
            }
            Err(e) => return Err(e),
        };
        let both = keyring_tokens.is_some() && file_tokens.is_some();
        let Some((winner, from_keyring)) = select_fresher_tokens(keyring_tokens, file_tokens)
        else {
            return Ok(None);
        };
        if both && service == Self::keyring_service() {
            if from_keyring {
                let _ = Self::remove_from_file(path, id, false);
            } else if let Some(entry) = entry {
                let _ = entry.delete_credential();
            }
        }
        Ok(Some(winner))
    }

    pub fn delete(&self, character_id: i64) -> AppResult<()> {
        tracing::debug!("[AUTH] explicitly removing current and legacy credentials");
        let _guard = self
            .store_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        // Sign-out must try every copy, even if an earlier one is inaccessible.
        let mut first_error = None;
        for (service, path) in [
            (
                EveConfig::LEGACY_KEYRING_SERVICE,
                self.legacy_fallback_path.as_deref(),
            ),
            (Self::keyring_service(), Some(self.fallback_path.as_path())),
        ] {
            if let Some(entry) = self.entry(service, character_id) {
                match entry.delete_credential() {
                    Ok(()) | Err(keyring::Error::NoEntry) => {}
                    Err(_) => {
                        first_error.get_or_insert_with(|| {
                            AppError::Message("Could not remove keyring credentials".into())
                        });
                    }
                }
            }
            if let Some(path) = path {
                let primary = service == Self::keyring_service();
                match Self::remove_from_file(path, character_id, primary) {
                    Ok(()) => {}
                    Err(AppError::Json(_)) if !primary => {
                        // Reads already ignore malformed data. Preserve the legacy file.
                        tracing::debug!("[AUTH] leaving corrupt legacy token file untouched");
                    }
                    Err(error) => {
                        first_error.get_or_insert(error);
                    }
                }
            }
        }
        if let Some(error) = first_error {
            tracing::warn!("[AUTH] could not remove all stored credentials");
            return Err(error);
        }
        Ok(())
    }

    /// Keyring entries cannot be enumerated portably. Include both files.
    pub fn file_character_ids(&self) -> AppResult<Vec<i64>> {
        tracing::debug!("[AUTH] TokenStore::file_character_ids");
        let _guard = self
            .store_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut ids = Vec::new();
        for path in std::iter::once(&self.fallback_path).chain(&self.legacy_fallback_path) {
            ids.extend(
                Self::read_file_map(path, false)?
                    .keys()
                    .filter_map(|k| k.parse::<i64>().ok()),
            );
        }
        ids.sort_unstable();
        ids.dedup();
        Ok(ids)
    }

    fn remove_from_file(path: &Path, id: i64, reset_corrupt: bool) -> AppResult<()> {
        let mut map = match Self::read_file_map(path, false) {
            Ok(map) => map,
            Err(AppError::Json(_)) if reset_corrupt => return write_private_file(path, "{}"),
            Err(e) => return Err(e),
        };
        if map.remove(&id.to_string()).is_some() {
            write_token_map(path, &map)?;
        }
        Ok(())
    }

    fn read_file_map(
        path: &Path,
        tolerate_corrupt: bool,
    ) -> AppResult<BTreeMap<String, TokenPayload>> {
        if !crate::storage::private_file_exists(path)? {
            return Ok(BTreeMap::new());
        }
        let mut file = std::fs::File::open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let opened = file.metadata()?;
            let current = path.symlink_metadata()?;
            if !current.is_file() || current.dev() != opened.dev() || current.ino() != opened.ino()
            {
                return Err(io::Error::other("token file changed while opening").into());
            }
        }
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        if text.trim().is_empty() {
            return Ok(BTreeMap::new());
        }
        match serde_json::from_str(&crate::auth::seal::open(text)) {
            Ok(map) => Ok(map),
            Err(_) if tolerate_corrupt => {
                tracing::warn!("[AUTH] ignoring corrupt fallback token file");
                Ok(BTreeMap::new())
            }
            Err(e) => Err(e.into()),
        }
    }
}

/// Prefer whichever decodable token set has a newer expiry timestamp so a
/// fallback rotation is never shadowed by a stale keyring entry (or vice versa).
fn select_fresher_tokens(
    keyring: Option<StoredTokens>,
    file: Option<StoredTokens>,
) -> Option<(StoredTokens, bool)> {
    match (keyring, file) {
        (Some(k), Some(f)) => {
            if f.expires_at_unix > k.expires_at_unix {
                Some((f, false))
            } else {
                Some((k, true))
            }
        }
        (Some(k), None) => Some((k, true)),
        (None, Some(f)) => Some((f, false)),
        (None, None) => None,
    }
}

fn write_token_map(path: &Path, map: &BTreeMap<String, TokenPayload>) -> AppResult<()> {
    let text = crate::auth::seal::close(serde_json::to_string_pretty(map)?)?;
    write_private_file(path, &text)
}

/// Atomically write with owner-only permissions (0600 on Unix) via a unique
/// sibling temp file and rename so concurrent crashes never leave a truncated file.
fn write_private_file(path: &Path, contents: &str) -> AppResult<()> {
    crate::storage::private_file_exists(path)?;
    let tmp = path.with_file_name(format!(".tokens-{:032x}.tmp", rand::random::<u128>()));
    let mut file = crate::storage::create_private_file(&tmp)?;
    let result = (|| -> io::Result<()> {
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(result?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(id: i64) -> StoredTokens {
        StoredTokens {
            character_id: id,
            access: AccessToken("secret-access-value".to_string()),
            refresh: RefreshToken("secret-refresh-value".to_string()),
            expires_at_unix: 4_000_000_000,
        }
    }

    #[test]
    fn delete_clears_active_credentials_despite_corrupt_legacy_file() {
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join("mimir");
        let store = TokenStore::new(root.path().join("vardis")).with_legacy_dir(legacy.clone());
        let old_path = legacy.join("tokens.json");
        let corrupt = "{corrupt legacy json";
        write_private_file(&old_path, corrupt).unwrap();
        store.save(&sample(42)).unwrap();
        let file = TokenStore::file_only(store.fallback_path.clone());
        file.save(&sample(42)).unwrap();
        let entry = store.entry(TokenStore::keyring_service(), 42).unwrap();
        assert!(entry.get_password().is_ok());

        let result = store.delete(42);
        assert!(matches!(entry.get_password(), Err(keyring::Error::NoEntry)));
        assert!(file.load(42).unwrap().is_none());
        assert!(store.load(42).unwrap().is_none());
        assert_eq!(std::fs::read_to_string(old_path).unwrap(), corrupt);
        result.unwrap();
    }

    #[test]
    fn delete_clears_active_file_despite_primary_keyring_error() {
        let root = tempfile::tempdir().unwrap();
        let store = TokenStore::new(root.path().join("vardis"));
        let file = TokenStore::file_only(store.fallback_path.clone());
        file.save(&sample(42)).unwrap();
        file.save(&sample(43)).unwrap();
        let entry = store.entry(TokenStore::keyring_service(), 42).unwrap();
        entry
            .get_credential()
            .downcast_ref::<keyring::mock::MockCredential>()
            .unwrap()
            .set_error(keyring::Error::NoStorageAccess("denied".into()));

        assert!(matches!(store.delete(42), Err(AppError::Message(_))));
        assert!(file.load(42).unwrap().is_none());
        assert_eq!(file.load(43).unwrap(), Some(sample(43)));
    }

    #[test]
    fn delete_returns_first_error_after_attempting_all_locations() {
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join("mimir");
        let store = TokenStore::new(root.path().join("vardis")).with_legacy_dir(legacy.clone());
        let old = store.entry(EveConfig::LEGACY_KEYRING_SERVICE, 42).unwrap();
        old.get_credential()
            .downcast_ref::<keyring::mock::MockCredential>()
            .unwrap()
            .set_error(keyring::Error::NoStorageAccess("denied".into()));
        let old_file = TokenStore::file_only(legacy.join("tokens.json"));
        old_file.save(&sample(42)).unwrap();
        store.save(&sample(42)).unwrap();
        // A directory in the primary file's place produces a second, distinct error.
        std::fs::create_dir_all(&store.fallback_path).unwrap();

        assert!(matches!(store.delete(42), Err(AppError::Message(_))));
        assert!(old_file.load(42).unwrap().is_none());
        let active = store.entry(TokenStore::keyring_service(), 42).unwrap();
        assert!(matches!(
            active.get_password(),
            Err(keyring::Error::NoEntry)
        ));
    }

    #[test]
    fn keyring_and_fallback_read_legacy_mimir_service_seamlessly() {
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join("mimir");
        let primary = root.path().join("vardis");
        let store = TokenStore::new(primary.clone()).with_legacy_dir(legacy.clone());
        let old_entry = crate::auth::keyring_entry("mimir", "7").unwrap();
        let new_entry = crate::auth::keyring_entry("vardis", "7").unwrap();
        let original = serde_json::to_string(&TokenPayload::from(&sample(7))).unwrap();
        old_entry.set_password(&original).unwrap();
        let old_file = TokenStore::file_only(legacy.join("tokens.json"));
        old_file.save(&sample(8)).unwrap();
        old_file.save(&sample(9)).unwrap();
        let bytes = std::fs::read(&old_file.fallback_path).unwrap();
        assert_eq!(store.load(7).unwrap(), Some(sample(7)));
        assert_eq!(store.load(8).unwrap(), Some(sample(8)));
        assert!(!primary.exists());
        let mut rotated = sample(7);
        rotated.refresh = RefreshToken("rotated-fixture".into());
        rotated.expires_at_unix -= 1;
        assert_eq!(
            store
                .save_refreshed(
                    &rotated,
                    sample(7).access.as_str(),
                    sample(7).refresh.as_str()
                )
                .unwrap(),
            RefreshSaveResult::Saved
        );
        assert_eq!(store.load(7).unwrap(), Some(rotated));
        assert!(new_entry.get_password().is_ok());
        assert_eq!(old_entry.get_password().unwrap(), original);
        let files = TokenStore::file_only(primary.join("tokens.json")).with_legacy_dir(legacy);
        let mut newer = sample(8);
        newer.refresh = RefreshToken("updated-file".into());
        files.save(&newer).unwrap();
        assert_eq!(store.load(8).unwrap(), Some(newer));
        assert_eq!(files.file_character_ids().unwrap(), [8, 9]);
        assert_eq!(std::fs::read(&old_file.fallback_path).unwrap(), bytes);
        store.delete(7).unwrap();
        store.delete(8).unwrap();
        assert!(store.load(7).unwrap().is_none());
        assert!(store.load(8).unwrap().is_none());
        assert_eq!(store.load(9).unwrap(), Some(sample(9)));
    }

    #[cfg(unix)]
    #[test]
    fn fallback_rejects_symlinks_for_reads_and_writes() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("other");
        let file = dir.path().join("tokens.json");
        std::fs::write(&other, b"{}").unwrap();
        symlink(&other, &file).unwrap();
        let store = TokenStore::file_only(file);
        assert!(store.load(7).is_err());
        assert!(store.save(&sample(7)).is_err());
        assert_eq!(std::fs::read(&other).unwrap(), b"{}");
        symlink(dir.path(), dir.path().join("link")).unwrap();
        let nested = TokenStore::file_only(dir.path().join("link/other"));
        assert!(nested.save(&sample(7)).is_err());
        assert_eq!(std::fs::read(&other).unwrap(), b"{}");
    }

    #[test]
    fn token_debug_never_contains_value() {
        let tokens = sample(1);
        let rendered = format!("{tokens:?} {:?} {:?}", tokens.access, tokens.refresh);
        assert!(!rendered.contains("secret-access-value"));
        assert!(!rendered.contains("secret-refresh-value"));
        assert!(rendered.contains("redacted"));
    }

    #[test]
    fn file_roundtrip_save_load_delete() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = TokenStore::file_only(dir.path().join("tokens.json"));
        assert!(store.load(42).expect("load empty").is_none());
        store.save(&sample(42)).expect("save");
        let loaded = store.load(42).expect("load").expect("present");
        assert_eq!(loaded.access.as_str(), "secret-access-value");
        assert_eq!(loaded.expires_at_unix, 4_000_000_000);
        assert_eq!(store.file_character_ids().expect("ids"), vec![42]);
        store.delete(42).expect("delete");
        assert!(store.load(42).expect("load gone").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn fallback_file_is_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tokens.json");
        TokenStore::file_only(path.clone())
            .save(&sample(7))
            .expect("save");
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn apply_refresh_keeps_old_refresh_when_omitted() {
        let mut tokens = sample(3);
        let response = TokenResponse {
            access_token: "new-access".to_string(),
            refresh_token: String::new(),
            expires_in: 1199,
            token_type: "Bearer".to_string(),
        };
        let claims = JwtClaims {
            exp: now_unix() + 1199,
            ..JwtClaims::default()
        };
        tokens.apply_refresh(&response, &claims);
        assert_eq!(tokens.access.as_str(), "new-access");
        assert_eq!(tokens.refresh.as_str(), "secret-refresh-value");
        assert_eq!(tokens.expires_at_unix, claims.exp);
        assert!(!tokens.needs_refresh_now());
    }

    #[test]
    fn concurrent_file_saves_preserve_all_characters() {
        use std::sync::Arc;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tokens.json");
        let store = Arc::new(TokenStore::file_only(path.clone()));
        let mut handles = Vec::new();
        for id in 101..=108 {
            let store = store.clone();
            handles.push(std::thread::spawn(move || {
                store.save(&sample(id)).expect("concurrent save succeeds");
            }));
        }
        for handle in handles {
            handle.join().expect("thread finished");
        }
        let ids = store.file_character_ids().expect("ids");
        assert_eq!(ids, vec![101, 102, 103, 104, 105, 106, 107, 108]);
        for id in 101..=108 {
            assert!(store.load(id).expect("load").is_some());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn select_fresher_tokens_prefers_higher_expiry() {
        let mut stale = sample(7);
        stale.access = AccessToken("old-token".to_string());
        stale.expires_at_unix = 100;
        let mut fresh = sample(7);
        fresh.access = AccessToken("new-token".to_string());
        fresh.expires_at_unix = 200;

        let (winner, from_keyring) =
            select_fresher_tokens(Some(stale.clone()), Some(fresh.clone())).expect("winner");
        assert!(!from_keyring);
        assert_eq!(winner.access.as_str(), "new-token");

        let (winner, from_keyring) =
            select_fresher_tokens(Some(fresh), Some(stale)).expect("winner");
        assert!(from_keyring);
        assert_eq!(winner.access.as_str(), "new-token");
    }

    #[test]
    fn corrupt_fallback_file_recovers_on_save_and_delete() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tokens.json");
        let store = TokenStore::file_only(path.clone());

        std::fs::write(&path, "{not valid json").expect("seed corrupt");
        store.save(&sample(9)).expect("save recovers corrupt file");
        let loaded = store.load(9).expect("load").expect("present");
        assert_eq!(loaded.access.as_str(), "secret-access-value");

        std::fs::write(&path, "{corrupt again").expect("re-corrupt");
        store.delete(9).expect("delete resets corrupt file");
        assert!(store.load(9).expect("load after delete").is_none());
    }

    #[test]
    fn corrupt_fallback_file_returns_none_on_load_for_reauth() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tokens.json");
        let store = TokenStore::file_only(path.clone());

        std::fs::write(&path, "{corrupt json").expect("seed corrupt");
        assert!(store.load(42).expect("load corrupt returns None").is_none());
    }

    #[test]
    fn delete_preserves_non_json_io_error_without_wiping_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Point fallback_path at an existing directory so read_to_string fails
        // with an I/O error rather than AppError::Json.
        let store = TokenStore::file_only(dir.path().to_path_buf());
        let err = store
            .delete(1)
            .expect_err("non-JSON I/O error must propagate");
        assert!(
            matches!(err, AppError::Io(_)),
            "expected AppError::Io, got {err}"
        );
    }

    #[test]
    fn save_refreshed_distinguishes_saved_deleted_and_superseded() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = TokenStore::file_only(dir.path().join("tokens.json"));
        let mut rotated = sample(42);
        rotated.access = AccessToken("rotated-access".to_string());
        rotated.refresh = RefreshToken("rotated-refresh".to_string());
        rotated.expires_at_unix = 4_000_001_000;

        // 1. Character missing -> Deleted without writing anything.
        assert_eq!(
            store
                .save_refreshed(&rotated, "secret-access-value", "secret-refresh-value")
                .expect("save_refreshed missing"),
            RefreshSaveResult::Deleted
        );
        assert!(store.load(42).expect("load empty").is_none());

        // 2. Snapshot matches -> Saved and persisted.
        store.save(&sample(42)).expect("seed initial");
        assert_eq!(
            store
                .save_refreshed(&rotated, "secret-access-value", "secret-refresh-value")
                .expect("save_refreshed matching"),
            RefreshSaveResult::Saved
        );
        let persisted = store.load(42).expect("load persisted").expect("present");
        assert_eq!(persisted, rotated);

        // 3. Re-authenticated with newer tokens while stale refresh ran -> Superseded.
        let mut relogin = sample(42);
        relogin.access = AccessToken("relogin-access".to_string());
        relogin.refresh = RefreshToken("relogin-refresh".to_string());
        relogin.expires_at_unix = 4_000_002_000;
        store.save(&relogin).expect("seed relogin");

        let mut stale_rotated = sample(42);
        stale_rotated.access = AccessToken("stale-access".to_string());
        stale_rotated.refresh = RefreshToken("stale-refresh".to_string());
        stale_rotated.expires_at_unix = 4_000_001_500;
        assert_eq!(
            store
                .save_refreshed(
                    &stale_rotated,
                    "secret-access-value",
                    "secret-refresh-value"
                )
                .expect("save_refreshed superseded"),
            RefreshSaveResult::Superseded(relogin.clone())
        );
        assert_eq!(
            store
                .load(42)
                .expect("load after superseded")
                .expect("present"),
            relogin
        );
    }
}
