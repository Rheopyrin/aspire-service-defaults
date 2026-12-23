//! The example `service` as a child process, with the environment an `AppHost` gives it. The
//! OpenTelemetry SDK reads the environment of its process and has one global state, so services
//! cannot run inside the test.

use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use reqwest::blocking::Client;

use crate::dashboard::{Dashboard, Protocol, wait_for};

/// Built here because `cargo test --test` does not build examples.
static EXECUTABLE: LazyLock<PathBuf> = LazyLock::new(|| {
    let mut build = Command::new(env!("CARGO"));
    let build = without_cargo_variables(&mut build)
        .args(["build", "--all-features", "--example", "service"])
        .arg("--message-format=json-render-diagnostics")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stderr(Stdio::inherit())
        .output()
        .unwrap();
    assert!(build.status.success());
    String::from_utf8(build.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find_map(|message| Some(message["executable"].as_str()?.into()))
        .unwrap()
});

/// Build scripts that depend on these variables, which `cargo test` sets, would run again.
fn without_cargo_variables(command: &mut Command) -> &mut Command {
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy();
        if name.starts_with("CARGO_PKG_") || name.starts_with("CARGO_MANIFEST_") {
            command.env_remove(&*name);
        }
    }
    command
}

/// Builds the service, for a command that will run it with cargo itself.
pub fn prepare(command: &mut Command) -> &mut Command {
    LazyLock::force(&EXECUTABLE);
    without_cargo_variables(command)
}

/// A name no other service has, also in a dashboard that outlives the test.
pub fn unique(name: &str) -> String {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    format!("{name}{}x{count}", std::process::id())
}

/// What an `AppHost` sets in development for a resource that exports to the dashboard.
pub fn exporting(name: &str, endpoint: &str, protocol: Protocol) -> Vec<(String, String)> {
    let instance = format!("service.instance.id={name}-1");
    [
        ("OTEL_SERVICE_NAME", name),
        ("OTEL_RESOURCE_ATTRIBUTES", instance.as_str()),
        ("OTEL_EXPORTER_OTLP_ENDPOINT", endpoint),
        ("OTEL_EXPORTER_OTLP_PROTOCOL", protocol.name()),
        ("OTEL_BSP_SCHEDULE_DELAY", "1000"),
        ("OTEL_BLRP_SCHEDULE_DELAY", "1000"),
        ("OTEL_METRIC_EXPORT_INTERVAL", "1000"),
        ("OTEL_TRACES_SAMPLER", "always_on"),
        ("OTEL_METRICS_EXEMPLAR_FILTER", "trace_based"),
    ]
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .to_vec()
}

pub struct Service {
    child: Child,
    output: Arc<Mutex<String>>,
    pub url: String,
}

/// How a stopped service ended.
pub struct Exit {
    pub status: ExitStatus,
    pub took: Duration,
    pub output: String,
}

impl Service {
    /// Runs a service that cannot start, and returns how it ended and what it wrote.
    pub fn fail(variables: &[(String, String)]) -> (ExitStatus, String) {
        run(&mut command(variables))
    }

    /// Starts with only these variables, and waits until the service listens.
    pub fn start(variables: &[(String, String)]) -> Self {
        let mut child = command(variables)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = Arc::default();
        collect(child.stdout.take().unwrap(), &output);
        collect(child.stderr.take().unwrap(), &output);
        let mut service = Self {
            child,
            output,
            url: String::new(),
        };
        service.url = wait_for("listening service", || {
            let output = service.output();
            let ended = service.child.try_wait().unwrap();
            assert!(ended.is_none(), "the service ended:\n{output}");
            let (_, rest) = output.split_once("listening on ")?;
            let (address, _) = rest.split_once('\n')?;
            Some(format!("http://{address}"))
        });
        service
    }

    /// Starts and exports to a dashboard, trusting its certificate if it has one.
    pub fn exporting_to(
        dashboard: &Dashboard,
        protocol: Protocol,
        name: &str,
        more: &[(&str, &str)],
    ) -> Self {
        let mut variables = exporting(name, &dashboard.endpoint(protocol), protocol);
        if let Some(directory) = dashboard.certificate_directory() {
            let directory = directory.to_str().unwrap().to_owned();
            variables.push(("SSL_CERT_DIR".to_owned(), directory));
        }
        let more = more.iter();
        variables.extend(more.map(|(key, value)| ((*key).to_owned(), (*value).to_owned())));
        Self::start(&variables)
    }

    /// Status and body of a GET request.
    pub fn get(&self, path: &str) -> (u16, String) {
        let client = Client::builder().no_proxy().build().unwrap();
        let response = client.get(format!("{}{path}", self.url)).send().unwrap();
        (response.status().as_u16(), response.text().unwrap())
    }

    pub fn output(&self) -> String {
        self.output.lock().unwrap().clone()
    }

    /// Asks the service to end, as an orchestrator does, and waits for it.
    pub fn stop(self) -> Exit {
        self.stop_with("-TERM")
    }

    /// Sends a signal, an option of `kill`, and waits for the end.
    pub fn stop_with(mut self, signal: &str) -> Exit {
        let start = Instant::now();
        let id = self.child.id().to_string();
        let sent = Command::new("kill").args([signal, &id]).status();
        assert!(sent.unwrap().success());
        let status = wait_for("end of the service", || self.child.try_wait().unwrap());
        Exit {
            status,
            took: start.elapsed(),
            output: self.output(),
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Runs a process to its end, and returns how it ended and what it wrote. One that does not end in
/// time is killed.
pub fn run(command: &mut Command) -> (ExitStatus, String) {
    /// Kills the process also when the test gives up on it.
    struct Running(Child);

    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let command = command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut running = Running(command.spawn().unwrap());
    let output = Arc::default();
    let readers = [
        collect(running.0.stdout.take().unwrap(), &output),
        collect(running.0.stderr.take().unwrap(), &output),
    ];
    let status = wait_for("end of the process", || running.0.try_wait().unwrap());
    for reader in readers {
        reader.join().unwrap();
    }
    let output = output.lock().unwrap().clone();
    (status, output)
}

fn command(variables: &[(String, String)]) -> Command {
    let mut command = Command::new(&*EXECUTABLE);
    command
        .env_clear()
        // The port is picked by the system: one that is free now may be taken a moment later.
        .env("PORT", "0")
        .env("NO_COLOR", "1")
        .envs(variables.iter().cloned());
    command
}

pub fn collect(stream: impl Read + Send + 'static, output: &Arc<Mutex<String>>) -> JoinHandle<()> {
    let output = Arc::clone(output);
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            let mut output = output.lock().unwrap();
            output.push_str(&line);
            output.push('\n');
        }
    })
}
