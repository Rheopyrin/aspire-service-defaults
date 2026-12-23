// Two instances of `examples/service.rs` under Aspire. Needs the .NET SDK 10 or later:
//
//   dotnet run --project examples/aspire/AppHost
//
// The profile `https` (`--launch-profile https`) needs the development certificate to be trusted,
// or no telemetry arrives: `dotnet dev-certs https --trust`.

var builder = DistributedApplication.CreateBuilder(args);

// The directory of the crate.
const string Crate = "../../..";

var catalog = builder.AddRustApp("catalog", Crate)
    .WithCargoExample("service")
    .WithHttpEndpoint(env: "PORT")
    .WithHttpHealthCheck("/health");

builder.AddRustApp("orders", Crate)
    .WithCargoExample("service")
    .WithHttpEndpoint(env: "PORT")
    .WithHttpHealthCheck("/health")
    .WithReference(catalog)
    .WaitFor(catalog);

builder.Build().Run();
