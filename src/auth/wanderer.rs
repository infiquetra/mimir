//! Separate namespace and no fallback to the pilot token store. Only the
//! Apple native backend is enabled by this package. Never use a mock keyring.
use sha2::{Digest, Sha256};

pub(crate) fn credential(
    pilot: i64,
    map: &str,
    entered: String,
    forget: bool,
) -> Result<Option<String>, ()> {
    if !cfg!(target_os = "macos") || !crate::exploration::wanderer::transport::valid_map(map) {
        return Err(());
    }
    let account = format!("{:x}", Sha256::digest(format!("{pilot}/{map}")));
    let entry = keyring::Entry::new("com.infiquetra.vardis.wanderer", &account).map_err(|_| ())?;
    if forget {
        return match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err(()),
        };
    }
    if entered.is_empty() {
        return entry.get_password().map(Some).map_err(|_| ());
    }
    if entered.len() > 2048 || !entered.bytes().all(|c| c.is_ascii_graphic()) {
        return Err(());
    }
    entry.set_password(&entered).map_err(|_| ())?;
    Ok(Some(entered))
}
