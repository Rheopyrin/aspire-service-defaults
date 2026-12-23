//! Which certificates the TLS clients of this crate trust.

use reqwest::Certificate;

use crate::discovery::Environment;

/// Certificates to trust besides those `reqwest` takes from the operating system.
///
/// Aspire passes its development certificate in `SSL_CERT_DIR`. The verifier `reqwest` uses knows
/// that variable only on Linux, where it then reads nothing else, so there the public roots have
/// to be added instead.
pub(crate) fn extra_roots(environment: &Environment) -> Vec<Certificate> {
    let configured = ["SSL_CERT_DIR", "SSL_CERT_FILE"]
        .iter()
        .any(|name| environment.get(name).is_some());
    let mut roots = Vec::new();
    if configured {
        roots.extend(rustls_native_certs::load_native_certs().certs);
    }
    #[cfg(all(unix, not(target_vendor = "apple")))]
    roots.extend_from_slice(webpki_root_certs::TLS_SERVER_ROOT_CERTS);
    roots
        .iter()
        .filter_map(|root| Certificate::from_der(root).ok())
        .collect()
}
