//! The real Aspire dashboard, started on first use and removed with the last test that holds it.

use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime};

use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose};
use reqwest::blocking::Client;
use serde_json::Value;
use testcontainers::core::{ContainerPort, IntoContainerPort, WaitFor};
use testcontainers::runners::SyncRunner;
use testcontainers::{Container, GenericImage, ImageExt};

const IMAGE: &str = "mcr.microsoft.com/aspire/dashboard";
const TAG: &str = "17.0.1";
const UI: ContainerPort = ContainerPort::Tcp(18888);
const GRPC: ContainerPort = ContainerPort::Tcp(18889);
const HTTP: ContainerPort = ContainerPort::Tcp(18890);
/// Reuses a running dashboard without TLS and keys: its ports for the UI, gRPC and HTTP, as in
/// `18888,18889,18890`.
const PORTS_VARIABLE: &str = "ASPIRE_DASHBOARD_PORTS";
pub const API_KEY: &str = "right";
const DEADLINE: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Grpc,
    Http,
}

impl Protocol {
    pub const BOTH: [Self; 2] = [Self::Grpc, Self::Http];

    pub fn name(self) -> &'static str {
        match self {
            Self::Grpc => "grpc",
            Self::Http => "http/protobuf",
        }
    }
}

pub struct Dashboard {
    ui: u16,
    grpc: u16,
    http: u16,
    /// The certificate of the endpoints, if they use TLS.
    certificate: Option<CertificateDirectory>,
    _container: Option<Container<GenericImage>>,
}

impl Dashboard {
    pub fn plain() -> Arc<Self> {
        static SHARED: Mutex<Weak<Dashboard>> = Mutex::new(Weak::new());
        shared(&SHARED, || {
            let Ok(ports) = std::env::var(PORTS_VARIABLE) else {
                return Self::start(image(), None);
            };
            let ports: Vec<u16> = ports.split(',').map(|port| port.parse().unwrap()).collect();
            let [ui, grpc, http] = ports[..] else {
                panic!("{PORTS_VARIABLE} needs three ports")
            };
            Self {
                ui,
                grpc,
                http,
                certificate: None,
                _container: None,
            }
        })
    }

    /// The dashboard of a running `AppHost`, for queries only: its other ports are not known.
    pub fn of_app_host(ui: u16) -> Self {
        Self {
            ui,
            grpc: 0,
            http: 0,
            certificate: None,
            _container: None,
        }
    }

    pub fn with_tls() -> Arc<Self> {
        static SHARED: Mutex<Weak<Dashboard>> = Mutex::new(Weak::new());
        shared(&SHARED, || {
            let (directory, certificate, key) = development_certificate();
            let image = image()
                .with_env_var("DOTNET_DASHBOARD_OTLP_ENDPOINT_URL", "https://+:18889")
                .with_env_var("DOTNET_DASHBOARD_OTLP_HTTP_ENDPOINT_URL", "https://+:18890")
                .with_env_var(
                    "ASPNETCORE_Kestrel__Certificates__Default__Path",
                    "/certificates/server.crt",
                )
                .with_env_var(
                    "ASPNETCORE_Kestrel__Certificates__Default__KeyPath",
                    "/certificates/server.key",
                )
                .with_copy_to("/certificates/server.crt", certificate.into_bytes())
                .with_copy_to("/certificates/server.key", key.into_bytes());
            Self::start(image, Some(directory))
        })
    }

    pub fn with_api_key() -> Arc<Self> {
        static SHARED: Mutex<Weak<Dashboard>> = Mutex::new(Weak::new());
        shared(&SHARED, || {
            let image = image()
                .with_env_var("ASPIRE_DASHBOARD_UNSECURED_ALLOW_ANONYMOUS", "false")
                .with_env_var("DASHBOARD__FRONTEND__AUTHMODE", "Unsecured")
                .with_env_var("DASHBOARD__API__PRIMARYAPIKEY", API_KEY)
                .with_env_var("DASHBOARD__OTLP__AUTHMODE", "ApiKey")
                .with_env_var("DASHBOARD__OTLP__PRIMARYAPIKEY", API_KEY);
            Self::start(image, None)
        })
    }

    fn start(
        image: testcontainers::ContainerRequest<GenericImage>,
        certificate: Option<CertificateDirectory>,
    ) -> Self {
        let container = image
            .start()
            .expect("start the dashboard; is Docker running?");
        // The dashboard may listen before Docker forwards the port to it.
        let port = |port| {
            let port = container.get_host_port_ipv4(port).unwrap();
            wait_for("forwarded port", || {
                TcpStream::connect(("127.0.0.1", port)).ok()
            });
            port
        };
        Self {
            ui: port(UI),
            grpc: port(GRPC),
            http: port(HTTP),
            certificate,
            _container: Some(container),
        }
    }

    /// The OTLP endpoint, as the `AppHost` would pass it.
    pub fn endpoint(&self, protocol: Protocol) -> String {
        let port = match protocol {
            Protocol::Grpc => self.grpc,
            Protocol::Http => self.http,
        };
        // An address instead of `localhost`, which resolves to IPv6 first and Docker does not
        // publish there.
        match self.certificate {
            Some(_) => format!("https://127.0.0.1:{port}"),
            None => format!("http://127.0.0.1:{port}"),
        }
    }

    /// The value for `SSL_CERT_DIR`.
    pub fn certificate_directory(&self) -> Option<&Path> {
        self.certificate
            .as_ref()
            .map(|directory| directory.0.as_path())
    }

    /// `/api/telemetry/{path}`; nothing until the dashboard knows the resource.
    pub fn query(&self, path: &str) -> Option<Value> {
        let url = format!("http://127.0.0.1:{}/api/telemetry/{path}", self.ui);
        let client = Client::builder().no_proxy().build().unwrap();
        let response = client.get(url).header("x-api-key", API_KEY).send().ok()?;
        if response.status() == 404 {
            return None;
        }
        Some(response.error_for_status().unwrap().json().unwrap())
    }

    /// The entry of a service in the list of resources, when it has all three signals.
    pub fn resource(&self, service: &str) -> Option<Value> {
        let resources = self.query("resources")?;
        let mut resources = resources.as_array()?.iter();
        let found = resources.find(|resource| resource["name"] == service)?;
        ["hasTraces", "hasLogs", "hasMetrics"]
            .iter()
            .all(|signal| found[*signal] == true)
            .then(|| found.clone())
    }

    pub fn spans(&self, service: &str) -> Vec<Span> {
        self.records(service, "spans", "resourceSpans", "scopeSpans", "spans")
            .into_iter()
            .map(|(_, value)| Span(value))
            .collect()
    }

    /// Each log with the name of its scope, which is the target of the event.
    pub fn logs(&self, service: &str) -> Vec<(String, Value)> {
        self.records(service, "logs", "resourceLogs", "scopeLogs", "logRecords")
    }

    fn records(
        &self,
        service: &str,
        signal: &str,
        resources: &str,
        scopes: &str,
        records: &str,
    ) -> Vec<(String, Value)> {
        let Some(reply) = self.query(&format!("{signal}?resource={service}&limit=10000")) else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for resource in reply["data"][resources].as_array().into_iter().flatten() {
            for scope in resource[scopes].as_array().into_iter().flatten() {
                let name = scope["scope"]["name"].as_str().unwrap_or_default();
                let records = scope[records].as_array().into_iter().flatten();
                found.extend(records.map(|record| (name.to_owned(), record.clone())));
            }
        }
        found
    }
}

pub struct Span(Value);

impl Span {
    pub fn name(&self) -> &str {
        self.0["name"].as_str().unwrap()
    }

    pub fn id(&self) -> &str {
        self.0["spanId"].as_str().unwrap()
    }

    pub fn trace(&self) -> &str {
        self.0["traceId"].as_str().unwrap()
    }

    pub fn parent(&self) -> Option<&str> {
        self.0["parentSpanId"].as_str().filter(|id| !id.is_empty())
    }

    pub fn attribute(&self, name: &str) -> Option<&str> {
        attribute(&self.0, name)
    }
}

pub fn attribute<'a>(record: &'a Value, name: &str) -> Option<&'a str> {
    let mut attributes = record["attributes"].as_array()?.iter();
    attributes.find(|attribute| attribute["key"] == name)?["value"]["stringValue"].as_str()
}

/// Polls until there is a value.
pub fn wait_for<T>(what: &str, mut poll: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(value) = poll() {
            return value;
        }
        assert!(start.elapsed() < DEADLINE, "no {what} after {DEADLINE:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn shared(slot: &Mutex<Weak<Dashboard>>, start: impl FnOnce() -> Dashboard) -> Arc<Dashboard> {
    let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
    slot.upgrade().unwrap_or_else(|| {
        let dashboard = Arc::new(start());
        *slot = Arc::downgrade(&dashboard);
        dashboard
    })
}

fn image() -> testcontainers::ContainerRequest<GenericImage> {
    GenericImage::new(IMAGE, TAG)
        .with_exposed_port(18888.tcp())
        .with_exposed_port(18889.tcp())
        .with_exposed_port(18890.tcp())
        .with_wait_for(WaitFor::message_on_stdout("OTLP/HTTP listening on: "))
        .with_startup_timeout(Duration::from_secs(180))
        .with_env_var("ASPIRE_DASHBOARD_UNSECURED_ALLOW_ANONYMOUS", "true")
}

/// A directory with one certificate, removed when dropped.
struct CertificateDirectory(PathBuf);

impl Drop for CertificateDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A certificate like the development certificate of ASP.NET Core, which signs itself and is no
/// authority: the directory an `AppHost` makes for it, the certificate and its key.
fn development_certificate() -> (CertificateDirectory, String, String) {
    let now = SystemTime::now();
    let day = Duration::from_secs(24 * 60 * 60);
    let names = ["localhost", "127.0.0.1"].map(str::to_owned);
    let mut certificate = CertificateParams::new(names).unwrap();
    certificate.is_ca = IsCa::ExplicitNoCa;
    certificate.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];
    certificate.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    // macOS rejects servers whose certificate is valid for too long.
    certificate.not_before = (now - day).into();
    certificate.not_after = (now + 30 * day).into();
    let key = KeyPair::generate().unwrap();
    let certificate = certificate.self_signed(&key).unwrap().pem();

    let name = format!("aspire-service-defaults-{}", std::process::id());
    let directory = CertificateDirectory(std::env::temp_dir().join(name));
    std::fs::create_dir_all(&directory.0).unwrap();
    // Named by its thumbprint, with a link named by the hash of its subject, as OpenSSL wants it.
    let file = directory
        .0
        .join("8CDC4A565543D9410B3DE12506B70B179BD6E8EC.pem");
    std::fs::write(&file, &certificate).unwrap();
    std::os::unix::fs::symlink(&file, directory.0.join("ce275665.0")).unwrap();
    (directory, certificate, key.serialize_pem())
}
