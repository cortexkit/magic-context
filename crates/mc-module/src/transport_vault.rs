//! Scoped reads from Claustrum over the daemon connection.

use std::sync::Arc;

use cortexkit_claustrum_client::{
    ClaustrumCredentialResolver, CredentialErrorClass, CredentialResolver, CredentialResolverError,
    ResolvedCredential,
};
use zeroize::Zeroizing;

use super::SharedConsumer;
use crate::vault::{Credential, ReadError, Source};

/// The vault itself, read with scoped reads over ck-mc's own consumer, as a
/// module reading under its own principal (`reserved:magic-context`) with an
/// exact read grant for each credential.
pub struct Claustrum {
    consumer: SharedConsumer,
    resolver: tokio::sync::OnceCell<ClaustrumCredentialResolver>,
}

impl Claustrum {
    pub fn over(consumer: SharedConsumer) -> Self {
        Self {
            consumer,
            resolver: tokio::sync::OnceCell::new(),
        }
    }

    async fn resolver(&self) -> Result<&ClaustrumCredentialResolver, ReadError> {
        self.resolver
            .get_or_try_init(|| async {
                let consumer = self.consumer.get().await.map_err(|error| {
                    ReadError::unavailable("connect", format!("daemon connection: {error}"))
                })?;
                Ok(ClaustrumCredentialResolver::with_consumer(Arc::clone(
                    consumer,
                )))
            })
            .await
    }
}

#[async_trait::async_trait]
impl Source for Claustrum {
    async fn read(&self, credential_id: &str) -> Result<Credential, ReadError> {
        let credential = self
            .resolver()
            .await?
            .get_scoped(credential_id)
            .await
            .map_err(|error| classify(&error))?;
        decode(&credential)
    }

    async fn report_auth_failure(
        &self,
        credential_id: &str,
        version: &str,
        status: u16,
    ) -> Result<(), ReadError> {
        let version = version.parse::<u64>().map_err(|_| {
            ReadError::refused("record_version", "the record version is not a number")
        })?;
        self.resolver()
            .await?
            .report_auth_failure(credential_id, version, status)
            .await
            .map(|_| ())
            .map_err(|error| classify(&error))
    }
}

/// Sort a vault error: what a later read may cure (the vault not reachable
/// or not up, which includes `unknown_module`, or busy) against a refusal
/// the person has to fix. The description is the client's own text, which
/// never carries a credential's value.
fn classify(error: &CredentialResolverError) -> ReadError {
    match error.class {
        CredentialErrorClass::Transient
        | CredentialErrorClass::Transport
        | CredentialErrorClass::Unavailable
        | CredentialErrorClass::InvalidResponse => {
            ReadError::unavailable(error.code(), error.to_string())
        }
        // The vault client doesn't identify terminal route refusals separately.
        // unknown_module means there was no vault to answer. The daemon can
        // also stop route-open retries with expected_back=false when the vault
        // won't return. Neither refusal says the API key has stopped working.
        CredentialErrorClass::Unclassified
            if error.code() == subc_protocol::error_codes::UNKNOWN_MODULE
                || subc_protocol::error_codes::is_retryable_route_open(error.code()) =>
        {
            ReadError::unavailable(error.code(), error.to_string())
        }
        _ => ReadError::refused(error.code(), error.to_string()),
    }
}

#[cfg(test)]
#[path = "transport_vault_classification_tests.rs"]
mod classification_tests;

/// A served credential as an API key: its bytes as text, without the
/// whitespace a pasted key often ends with.
fn decode(credential: &ResolvedCredential) -> Result<Credential, ReadError> {
    let text = std::str::from_utf8(credential.expose())
        .map_err(|_| ReadError::refused("not_text", "the credential is not text"))?
        .trim();
    if text.is_empty() {
        return Err(ReadError::refused("empty", "the credential is empty"));
    }
    Ok(Credential {
        secret: Zeroizing::new(text.to_owned()),
        version: credential.record_version.clone(),
    })
}
