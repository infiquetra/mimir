//! EVE SSO authentication: PKCE OAuth, localhost callback, token storage.
//! Token values are never logged (`[AUTH]` tag).

pub mod callback_server;
pub mod jwt_verify;
pub mod oauth;
pub mod token_store;
pub(crate) mod wanderer;

pub use callback_server::{CallbackParams, CallbackServer};
pub use jwt_verify::JwtVerifier;
pub use oauth::{
    build_authorize_url, create_authorization_request, exchange_code, generate_pkce,
    generate_state, parse_jwt_claims, refresh_access_token, revoke_token, AuthorizationRequest,
    JwtClaims, PkcePair, TokenResponse,
};
pub use token_store::{AccessToken, RefreshToken, StoredTokens, TokenStore};

#[cfg(not(test))]
pub(crate) fn keyring_entry(
    service: &str,
    user: &str,
) -> keyring::Result<std::sync::Arc<keyring::Entry>> {
    let entry = keyring::Entry::new(service, user)?;
    // keyring 3 silently uses an entry-local mock on unsupported platforms.
    // A successful write there vanishes when the Entry is dropped.
    if entry.get_credential().is::<keyring::mock::MockCredential>() {
        return Err(keyring::Error::NoStorageAccess(
            "no persistent keyring".into(),
        ));
    }
    Ok(std::sync::Arc::new(entry))
}

// Give each test its own service/account namespace. Even on macOS, no unit
// test can read, overwrite or delete an entry from the operator's Keychain.
#[cfg(test)]
pub(crate) fn keyring_entry(
    service: &str,
    user: &str,
) -> keyring::Result<std::sync::Arc<keyring::Entry>> {
    use std::{cell::RefCell, collections::HashMap, sync::Arc};
    type Entries = HashMap<(String, String), Arc<keyring::Entry>>;
    thread_local! { static ENTRIES: RefCell<Entries> = RefCell::default(); }
    ENTRIES.with(|entries| {
        Ok(entries
            .borrow_mut()
            .entry((service.to_owned(), user.to_owned()))
            .or_insert_with(|| {
                let mock = Box::<keyring::mock::MockCredential>::default();
                Arc::new(keyring::Entry::new_with_credential(mock))
            })
            .clone())
    })
}
