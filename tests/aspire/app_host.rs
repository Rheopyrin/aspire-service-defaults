//! The sample `examples/aspire/AppHost`, run by the real Aspire. Needs the .NET SDK, and NuGet for
//! the first build.

use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::blocking::Client;

use crate::dashboard::{API_KEY, Dashboard, wait_for};
use crate::service::{collect, prepare};

const PROJECT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/aspire/AppHost");
/// Less than the 15 seconds after SIGTERM when Aspire kills a service.
const GRACE: Duration = Duration::from_secs(10);

struct AppHost {
    child: Child,
    output: Arc<Mutex<String>>,
}

impl AppHost {
    fn start() -> Self {
        let mut build = dotnet();
        let status = build.args(["build", PROJECT]).status();
        assert!(status.expect("run dotnet; is the SDK installed?").success());

        // Without a launch profile all ports are picked by the system.
        let mut child = prepare(&mut dotnet())
            .args(["run", "--no-build", "--no-launch-profile", "--project"])
            .arg(PROJECT)
            .env("DOTNET_ENVIRONMENT", "Development")
            .env("ASPIRE_ALLOW_UNSECURED_TRANSPORT", "true")
            .env("ASPIRE_VERSION_CHECK_DISABLED", "true")
            // A key that is not given is generated and saved in the user secrets.
            .env("AppHost__DashboardApiKey", API_KEY)
            .env("AppHost__OtlpApiKey", API_KEY)
            .env("Logging__LogLevel__Aspire.Hosting.Health", "Debug")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = Arc::default();
        collect(child.stdout.take().unwrap(), &output);
        collect(child.stderr.take().unwrap(), &output);
        Self { child, output }
    }

    /// Waits until the `AppHost` has written this, and returns the rest of the line.
    fn wait_for_output(&mut self, text: &str) -> String {
        wait_for(text, || {
            let output = self.output.lock().unwrap().clone();
            let ended = self.child.try_wait().unwrap();
            assert!(ended.is_none(), "the AppHost ended:\n{output}");
            let (_, rest) = output.split_once(text)?;
            Some(rest.split_once('\n')?.0.trim().to_owned())
        })
    }

    /// Asks `dotnet run` to end, and waits until nothing is left. The services are stopped by the
    /// orchestrator, a process of its own that ends last, also when the `AppHost` had to be killed.
    fn stop(&mut self) -> Duration {
        let start = Instant::now();
        let id = self.child.id().to_string();
        let app_host = pgrep(&["-P", &id]);
        if self.child.try_wait().unwrap().is_none() {
            signal("-TERM", &id);
        }
        while self.child.try_wait().unwrap().is_none() {
            if start.elapsed() > GRACE {
                signal("-KILL", &app_host);
                signal("-KILL", &id);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let orchestrator = format!("dcp start-apiserver --monitor {app_host} ");
        while !app_host.is_empty() && !pgrep(&["-f", &orchestrator]).is_empty() {
            if start.elapsed() > 3 * GRACE {
                eprintln!("still running: {orchestrator}");
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        start.elapsed()
    }
}

impl Drop for AppHost {
    fn drop(&mut self) {
        self.stop();
    }
}

fn pgrep(arguments: &[&str]) -> String {
    let output = Command::new("pgrep").args(arguments).output().unwrap();
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn signal(signal: &str, id: &str) {
    let _ = Command::new("kill").args([signal, id]).status();
}

fn dotnet() -> Command {
    let mut command = Command::new("dotnet");
    command
        .env("DOTNET_CLI_TELEMETRY_OPTOUT", "1")
        .env("ASPIRE_CLI_TELEMETRY_OPTOUT", "true")
        // Where the build puts the orchestrator and the dashboard, instead of the home directory.
        .env(
            "ASPIRE_HOME",
            concat!(env!("CARGO_MANIFEST_DIR"), "/target/aspire"),
        );
    command
}

/// The port of a service, from its own log.
fn port(dashboard: &Dashboard, service: &str) -> u16 {
    wait_for("log with the port", || {
        let logs = dashboard.logs(service).into_iter();
        let mut lines =
            logs.filter_map(|(_, log)| Some(log["body"]["stringValue"].as_str()?.into()));
        let line: String = lines.find(|line: &String| line.starts_with("listening on "))?;
        line.rsplit(':').next()?.parse().ok()
    })
}

#[test]
#[ignore = "needs the .NET SDK; run `make test-aspire`"]
fn the_sample_runs_under_a_real_app_host() {
    let mut app_host = AppHost::start();
    let url = app_host.wait_for_output("- Dashboard:");
    let ui = url.rsplit(':').next().unwrap().parse().unwrap();
    let dashboard = Dashboard::of_app_host(ui);
    // Written once the AppHost found the resource running and healthy.
    for service in ["catalog", "orders"] {
        app_host.wait_for_output(&format!("Resource '{service}' is ready."));
    }

    let ports = ["catalog", "orders"].map(|service| port(&dashboard, service));
    let client = Client::builder().no_proxy().build().unwrap();
    let url = format!("http://127.0.0.1:{}/orders/7", ports[1]);
    let answer = client.get(url).send().unwrap().text().unwrap();
    assert_eq!(answer, "order 7: 200 OK, item 7 costs 70 EUR");

    let spans = |service: &str| {
        wait_for("spans", || {
            let spans = dashboard.spans(service);
            (spans.len() == 2).then_some(spans)
        })
    };
    let (catalog, orders) = (spans("catalog"), spans("orders"));
    let call = orders.iter().find(|span| span.name() == "GET").unwrap();
    let item = catalog.iter().find(|span| span.name() == "GET /items/{id}");
    let item = item.unwrap();
    assert_eq!(item.parent(), Some(call.id()));
    for span in catalog.iter().chain(&orders) {
        assert_eq!(span.trace(), call.trace());
    }
    // The address the AppHost passes is that of its proxy, not of the service.
    let direct = format!("http://localhost:{}/items/7", ports[0]);
    assert_ne!(call.attribute("url.full"), Some(direct.as_str()));
    for (service, body) in [
        ("orders", "asking the catalog"),
        ("catalog", "looking up an item"),
    ] {
        wait_for("log in the trace", || {
            let mut logs = dashboard.logs(service).into_iter();
            logs.find(|(_, log)| {
                log["body"]["stringValue"] == body && log["traceId"] == call.trace()
            })
        });
        wait_for("all signals", || dashboard.resource(service));
    }

    let took = app_host.stop();
    assert!(took < GRACE, "a service had to be killed: {took:?}");
    for port in ports {
        assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
    }
}
