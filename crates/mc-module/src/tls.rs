/// Library callers and tests can build clients without going through ck-mc's
/// main. Pick AWS-LC before the HTTP or NATS client looks up the process default.
pub(crate) fn ensure_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    }
}

#[cfg(test)]
#[path = "tls_tests.rs"]
mod tests;
