# aspire-service-defaults

[![CI](https://github.com/Rheopyrin/aspire-service-defaults/actions/workflows/ci.yml/badge.svg)](https://github.com/Rheopyrin/aspire-service-defaults/actions/workflows/ci.yml)

An unofficial Rust analogue of the `ServiceDefaults` project of .NET Aspire. It gives an [axum]
service what every service of an Aspire application has: traces, metrics and logs in the dashboard,
health endpoints, service discovery and a resilient HTTP client.

This project is not affiliated with or endorsed by Microsoft. .NET Aspire is a trademark of Microsoft.

```sh
cargo add aspire-service-defaults
cargo add axum
cargo add tokio --features full
```

## A service

```rust,no_run
use aspire_service_defaults::{ServiceDefaults, health::HealthChecks, shutdown_signal};
use axum::{Router, routing::get};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let defaults = ServiceDefaults::init(env!("CARGO_PKG_NAME"))?;
    let client = defaults.http_client()?;
    let app = Router::new().route("/", get(async move || {
        let items = client.get("https+http://catalog/items").send().await;
        items.map_or_else(|error| error.to_string(), |items| items.status().to_string())
    }));
    let port = std::env::var("PORT")?.parse()?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    axum::serve(listener, defaults.apply(app, HealthChecks::new()))
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}
```

In a container bind `0.0.0.0` instead of `127.0.0.1`.

## The AppHost

`AddRustApp` comes from the package `Aspire.Hosting.Rust`, which is a preview. The second argument is
the directory of the crate.

```csharp
var catalog = builder.AddRustApp("catalog", "../catalog")
    .WithHttpEndpoint(env: "PORT")
    .WithHttpHealthCheck("/health");

builder.AddRustApp("orders", "../orders")
    .WithHttpEndpoint(env: "PORT")
    .WithHttpHealthCheck("/health")
    .WithReference(catalog);
```

- `WithHttpEndpoint(env: "PORT")` passes the port to listen on in `PORT`.
- `WithReference(catalog)` passes the address of `catalog`, so that `https+http://catalog` resolves.
- `WithHttpHealthCheck("/health")` makes the AppHost poll that endpoint.
- The settings of the telemetry need no code: Aspire sets the `OTEL_*` variables itself.

[`examples/aspire/AppHost`](examples/aspire/AppHost) is a complete one that runs
[`examples/service.rs`](examples/service.rs) twice.

## What it does

The parts also work on their own.

- `telemetry` sends the spans and events of `tracing`, and metrics of the crate `opentelemetry`, over
  OTLP, by gRPC or HTTP. Without `OTEL_EXPORTER_OTLP_ENDPOINT` only the console output remains.
- `axum::TelemetryLayer` gives each request a span and records its duration and the number of active
  requests. A request lasts until its response body is sent, a WebSocket only until the handshake.
- `health` serves `/health`, which runs all checks, and `/alive`, which runs only the liveness checks.
- `discovery` reads the variables `services__*` and `ConnectionStrings__*`, and resolves addresses such
  as `https+http://catalog`, `http://_admin.catalog` and `https://catalog`.
- `http_client` is a `reqwest` client that resolves such addresses, limits and retries requests, and
  passes the trace on.

| Setting | Default |
|---|---|
| OTLP protocol, `OTEL_EXPORTER_OTLP_PROTOCOL` | `http/protobuf`; Aspire sets `grpc` |
| Logs, `RUST_LOG` | `info` |
| Spans | level `INFO` and above, whatever `RUST_LOG` says |
| Shutdown of the telemetry | 5 s at most |
| HTTP client: total time until the response headers arrive, retries included | 30 s |
| HTTP client: time of an attempt until the response headers arrive | 10 s |
| HTTP client: retries | 3, exponential from 2 s with jitter, or as `Retry-After` says |
| HTTP client: retried | transport errors, timeouts, statuses 408, 429 and 500 or above |
| HTTP client: methods | idempotent ones; others only when no connection could be made |

## Good to know

- **SIGTERM.** Aspire ends services with SIGTERM. Without `shutdown_signal()` the process ends at once
  and loses its last telemetry.
- **The health endpoints are always there**, in production too, and need no authentication. The .NET
  template maps them only in development. Keep them from the public where that matters.
- **Health requests are not traced**, nor is what a check calls, even with the sampler `always_on`. They
  are in the metrics. A service that a check calls and that samples everything still has its own span.
  In an application that does not use `init`, what a check calls stays out of the traces only with a
  parent-based sampler.
- **HTTPS.** With the AppHost profile `https` the telemetry goes to an endpoint with the development
  certificate of .NET. This crate trusts what Aspire puts into `SSL_CERT_DIR`, but Aspire sets that only
  when the system trusts the certificate (`dotnet dev-certs https --trust`). Otherwise no telemetry
  arrives.
- **A POST can be sent twice** in one case: the server answers it with a redirect to an address where no
  connection can be made. `reqwest` does not tell this from a failed first connection. To rule it out,
  build the client with `HttpClientBuilder` on a `reqwest` client that follows no redirects.
- **`init` installs the global `tracing` subscriber.** An application with its own can use the other
  parts with the layer of `tracing-opentelemetry` 0.34.

Other differences from the .NET template:

- The HTTP client has no circuit breaker and no rate limiter, and does not retry a POST after a failed
  answer. `retry_non_idempotent_methods(true)` turns that on.
- Each request starts at the first endpoint of a service and goes to the next with each retry; .NET
  goes round-robin over all requests.
- An address to resolve needs a scheme.

## Features

| Feature | Default | Adds |
|---|---|---|
| `axum` | yes | the telemetry layer and the health router |
| `reqwest` | yes | the HTTP client |

Telemetry, service discovery and the health checks themselves are always there.

## Rust version

1.88 or later.

## Licence

[MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), at your choice.

[axum]: https://docs.rs/axum
