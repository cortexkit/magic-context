/// Library callers and tests can build clients without going through ck-mc's
/// main. Pick AWS-LC before the HTTP or NATS client looks up the process default.
pub(crate) fn ensure_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    }
}

/// The settings of the module's own connections to the internet.
///
/// Some antivirus programs and company networks open encrypted connections and
/// close them again with a certificate of their own, which stands only on the
/// computer's list. That list is asked when the built-in one doesn't know the
/// issuer. Whoever administers the computer can add to it, so these settings
/// are not for the bus or for anything signed.
pub(crate) fn internet_config() -> Option<rustls::ClientConfig> {
    ensure_provider();
    let provider = rustls::crypto::CryptoProvider::get_default()?.clone();
    let mut config = cortexkit_tls::client_config(provider).ok()?;
    // What reqwest offers by itself when its `http2` feature is off.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Some(config)
}

#[cfg(test)]
#[path = "tls_tests.rs"]
mod tests;
