//! Which certificates the TLS clients of this crate trust.

use reqwest::Certificate;
use rustls::RootCertStore;
use rustls::pki_types::CertificateDer;
use rustls_native_certs::CertificateResult;

use crate::discovery::Environment;

/// The certificates of the operating system or, when these are set, of `SSL_CERT_DIR` and
/// `SSL_CERT_FILE` instead.
pub(crate) fn native_roots() -> Vec<CertificateDer<'static>> {
    usable(rustls_native_certs::load_native_certs())
}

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
        roots.extend(native_roots());
    }
    #[cfg(all(unix, not(target_vendor = "apple")))]
    roots.extend_from_slice(webpki_root_certs::TLS_SERVER_ROOT_CERTS);
    for_reqwest(&roots)
}

fn for_reqwest(roots: &[CertificateDer<'_>]) -> Vec<Certificate> {
    roots
        .iter()
        .filter_map(|root| Certificate::from_der(root).ok())
        .collect()
}

/// Builds a client that trusts `roots`. The verifier of macOS rejects some certificates that
/// [`usable`] lets through, and all others with them. Those are looked for only when `build` fails,
/// since each takes a client of its own; they are removed from `roots`, with a warning.
pub(crate) fn build_client<C, E>(
    roots: &mut Vec<Certificate>,
    build: impl Fn(Vec<Certificate>) -> Result<C, E>,
) -> Result<C, E> {
    let error = match build(roots.clone()) {
        Ok(client) => return Ok(client),
        Err(error) => error,
    };
    let try_with = |roots| reqwest::Client::builder().tls_certs_merge(roots).build();
    if try_with(Vec::new()).is_err() {
        // The certificates are not the cause.
        return Err(error);
    }
    roots.retain(|root| {
        let tried = try_with(vec![root.clone()]);
        if let Err(error) = &tried {
            tracing::warn!(?error, "a malformed certificate is not trusted");
        }
        tried.is_ok()
    });
    build(roots.clone())
}

/// Leaves out, with a warning, what is no certificate: a verifier given one such file rejects all
/// of them, and the application would not start.
fn usable(loaded: CertificateResult) -> Vec<CertificateDer<'static>> {
    for error in loaded.errors {
        tracing::warn!(%error, "some trusted certificates could not be loaded");
    }
    let mut certificates = loaded.certs;
    certificates.retain(|certificate| {
        let valid = RootCertStore::empty().add(certificate.clone());
        if let Err(error) = &valid {
            tracing::warn!(%error, "a malformed certificate is not trusted");
        }
        valid.is_ok()
    });
    certificates
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn a_malformed_certificate_does_not_spoil_the_others() {
        let key = rcgen::KeyPair::generate().unwrap();
        let good = rcgen::CertificateParams::new(["localhost".to_owned()]);
        let good = good.unwrap().self_signed(&key).unwrap();
        let name = format!("aspire-service-defaults-tls-{}", std::process::id());
        let directory = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&directory).unwrap();
        let pem = |content| {
            format!("-----BEGIN CERTIFICATE-----\n{content}\n-----END CERTIFICATE-----\n")
        };
        for (name, content) in [
            ("good.pem", good.pem()),
            ("no-certificate.pem", pem("aGVsbG8gd29ybGQ=")),
            ("no-base64.pem", pem("???")),
            ("readme.txt", "no PEM at all".to_owned()),
        ] {
            std::fs::write(directory.join(name), content).unwrap();
        }
        let missing = Path::new("/nonexistent");
        let loaded = rustls_native_certs::load_certs_from_paths(Some(missing), Some(&directory));
        std::fs::remove_dir_all(&directory).unwrap();
        assert!(!loaded.errors.is_empty());
        assert_eq!(loaded.certs.len(), 2);
        let build = |roots: &[CertificateDer<'_>]| {
            let builder = reqwest::Client::builder().tls_certs_merge(for_reqwest(roots));
            builder.build()
        };
        // Should this pass one day, `usable` need not check any more.
        assert!(build(&loaded.certs).is_err());

        let roots = usable(loaded);
        assert_eq!(roots, [good.der().clone()]);
        build(&roots).unwrap();
    }

    #[test]
    fn a_certificate_only_the_system_rejects_does_not_spoil_the_others() {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut good = rcgen::CertificateParams::new(["localhost".to_owned()]).unwrap();
        // A random one may contain the bytes looked for below.
        good.serial_number = Some(1.into());
        let good = good.self_signed(&key).unwrap().der().clone();
        let mut damaged = good.to_vec();
        // The tag and the length of the first date, a `UTCTime`; its first digit follows.
        let date = damaged.windows(2).position(|bytes| bytes == [0x17, 13]);
        damaged[date.unwrap() + 2] = b'x';
        let mut loaded = CertificateResult::default();
        loaded.certs = vec![damaged.into(), good];
        let certificates = usable(loaded);
        assert_eq!(certificates.len(), 2);

        let build = |roots| reqwest::Client::builder().tls_certs_merge(roots).build();
        let mut roots = for_reqwest(&certificates);
        // Elsewhere the verifier reads certificates as `usable` does and takes both.
        let expected = if cfg!(target_vendor = "apple") {
            assert!(build(roots.clone()).is_err());
            1
        } else {
            2
        };
        build_client(&mut roots, build).unwrap();
        assert_eq!(roots.len(), expected);
        build_client(&mut roots, build).unwrap();
    }

    #[test]
    fn a_failure_with_another_cause_leaves_the_certificates_alone() {
        let key = rcgen::KeyPair::generate().unwrap();
        let good = rcgen::CertificateParams::new(["localhost".to_owned()]);
        let good = good.unwrap().self_signed(&key).unwrap().der().clone();
        let mut roots = for_reqwest(&[good]);
        let built: Result<(), _> = build_client(&mut roots, |_| Err("no thread"));
        assert_eq!(built, Err("no thread"));
        assert_eq!(roots.len(), 1);
    }
}
