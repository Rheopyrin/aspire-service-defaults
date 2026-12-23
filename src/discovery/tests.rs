use super::*;

fn discovery(variables: &[(&str, &str)]) -> ServiceDiscovery {
    ServiceDiscovery::new(&variables.iter().copied().collect())
}

fn resolve(variables: &[(&str, &str)], address: &str) -> String {
    discovery(variables).resolve(address).unwrap().to_string()
}

fn resolve_all(variables: &[(&str, &str)], address: &str) -> Vec<String> {
    discovery(variables)
        .resolve_all(address)
        .unwrap()
        .iter()
        .map(Url::to_string)
        .collect()
}

const BOTH: &[(&str, &str)] = &[
    ("services__basket__http__0", "http://localhost:5001"),
    ("services__basket__https__0", "https://localhost:7001"),
];

#[test]
fn schemes_are_tried_in_the_listed_order() {
    assert_eq!(
        resolve(BOTH, "https+http://basket"),
        "https://localhost:7001/"
    );
    assert_eq!(
        resolve(BOTH, "http+https://basket"),
        "http://localhost:5001/"
    );
    assert_eq!(resolve(BOTH, "http://basket"), "http://localhost:5001/");
    assert_eq!(
        resolve(&BOTH[..1], "https+http://basket"),
        "http://localhost:5001/"
    );
}

#[test]
fn a_scheme_without_endpoints_passes_through() {
    assert_eq!(resolve(&BOTH[..1], "https://basket/a"), "https://basket/a");
}

#[test]
fn names_and_schemes_ignore_case() {
    let variables = [("SERVICES__Basket-Api__HTTP__0", "http://localhost:1")];
    assert_eq!(
        resolve(&variables, "HTTP://BASKET-api"),
        "http://localhost:1/"
    );
    assert_eq!(
        resolve(&variables, "https+HTTP://Basket-Api"),
        "http://localhost:1/"
    );
}

#[test]
fn named_endpoints() {
    let variables = [
        ("services__basket__http__0", "http://localhost:1"),
        ("services__basket__dashboard__0", "https://localhost:9999"),
    ];
    assert_eq!(
        resolve(&variables, "https+http://_dashboard.basket/ui"),
        "https://localhost:9999/ui"
    );
    // A URL of a scheme that was not asked for is not used; the prefix never reaches DNS.
    assert_eq!(
        resolve(&variables, "http://_dashboard.basket:81/ui"),
        "http://basket:81/ui"
    );
    assert_eq!(
        resolve(&variables, "https+http://_missing.basket/ui"),
        "https://basket/ui"
    );
}

#[test]
fn malformed_endpoint_prefixes_are_part_of_the_host() {
    for address in ["http://_.basket/", "http://_basket/", "http://_a.basket./"] {
        assert_eq!(resolve(&[], address), address);
    }
}

#[test]
fn unknown_hosts_pass_through() {
    assert_eq!(
        resolve(BOTH, "https+http://catalog:81/items?q=1"),
        "https://catalog:81/items?q=1"
    );
    for address in ["https://user@example.com/a?b=c#d", "http://[::1]:5000/"] {
        assert_eq!(resolve(BOTH, address), address);
    }
}

#[test]
fn default_endpoint_wins_over_the_scheme() {
    let variables = [
        ("services__basket__default__0", "http://default:1"),
        ("services__basket__https__0", "https://secure:2"),
    ];
    assert_eq!(
        resolve(&variables, "https+http://basket"),
        "http://default:1/"
    );
    // As in .NET, the `https` endpoint is not considered once `default` exists.
    assert_eq!(resolve(&variables, "https://basket"), "https://basket/");
}

#[test]
fn endpoint_urls_are_filtered_by_the_most_preferred_scheme() {
    let variables = [
        ("services__basket__grpc__0", "http://a:1"),
        ("services__basket__grpc__1", "https://b:2"),
        ("services__basket__grpc__2", "https://c:3"),
        ("services__basket__http__0", "https://upgraded:4"),
    ];
    assert_eq!(
        resolve_all(&variables, "https+http://_grpc.basket"),
        ["https://b:2/", "https://c:3/"]
    );
    assert_eq!(
        resolve_all(&variables, "http://_grpc.basket"),
        ["http://a:1/"]
    );
    assert_eq!(
        resolve(&variables, "https+http://basket"),
        "https://upgraded:4/"
    );
}

#[test]
fn all_endpoints_come_in_numeric_index_order() {
    let variables = [
        ("services__basket__http__10", "http://k"),
        ("services__basket__http__2", "http://c"),
        ("services__basket__http__0", "http://a"),
    ];
    assert_eq!(
        resolve_all(&variables, "http://basket/x"),
        ["http://a/x", "http://c/x", "http://k/x"]
    );
    assert_eq!(resolve(&variables, "http://basket/x"), "http://a/x");
    assert_eq!(resolve_all(&[], "http://basket/x"), ["http://basket/x"]);
}

#[test]
fn of_variables_that_differ_only_in_case_the_last_wins() {
    // Upper case sorts first in `Environment`.
    let variables = [
        ("services__basket__http__0", "http://lower"),
        ("services__Basket__http__0", "http://upper"),
        ("services__basket__http__1", "http://second"),
    ];
    assert_eq!(
        resolve_all(&variables, "http://basket"),
        ["http://lower/", "http://second/"]
    );
}

#[test]
fn white_space_around_an_address_is_ignored() {
    let expected = "http://localhost:5001/x";
    assert_eq!(resolve(BOTH, " http://basket/x"), expected);
    assert_eq!(resolve(BOTH, "\thttp://basket/x\n"), expected);
}

#[test]
fn ipv6_endpoints() {
    let variables = [
        ("services__basket__http__0", "http://[::1]:5000/api"),
        ("services__basket__https__0", "https://[2001:db8::1]"),
    ];
    let address = "http://basket:81/x";
    assert_eq!(resolve(&variables, address), "http://[::1]:5000/api/x");
    let address = "https://basket:81/x";
    assert_eq!(resolve(&variables, address), "https://[2001:db8::1]/x");
}

#[test]
fn path_query_and_port() {
    let variables = [
        ("services__plain__https__0", "https://host"),
        (
            "services__based__http__0",
            "http://host:1/api/v1/?ignored=1",
        ),
        ("services__queue__tcp__0", "tcp://host:5672"),
    ];
    assert_eq!(
        resolve(&variables, "https+http://plain:8080/a%20b/?x=1&y=%2F"),
        "https://host/a%20b/?x=1&y=%2F"
    );
    assert_eq!(
        resolve(&variables, "http://based/items?x=1"),
        "http://host:1/api/v1/items?x=1"
    );
    assert_eq!(resolve(&variables, "http://based"), "http://host:1/api/v1/");
    assert_eq!(resolve(&variables, "tcp://_tcp.queue"), "tcp://host:5672");
}

#[test]
fn malformed_variables_fail_only_their_own_endpoint() {
    let discovery = discovery(&[
        ("services__basket__http__0", "http://localhost:1"),
        ("services__basket__http__x", "http://localhost:2"),
        ("services__basket__https__3", "localhost:8080"),
        ("services__basket__grpc__0", "http://localhost:3"),
    ]);
    assert_eq!(
        discovery.resolve("http://basket"),
        Err(DiscoveryError::InvalidIndex {
            service: "basket".into(),
            endpoint: "http".into(),
            index: "x".into(),
        })
    );
    assert_eq!(
        discovery.resolve_all("https://basket"),
        Err(DiscoveryError::InvalidEndpoint {
            service: "basket".into(),
            endpoint: "https".into(),
            index: 3,
        })
    );
    assert!(discovery.resolve("http://_grpc.basket").is_ok());
}

#[test]
fn addresses_that_are_not_urls_are_rejected() {
    for address in [
        "",
        "basket",
        "/items",
        "://basket",
        "+http://basket",
        "http://",
    ] {
        assert!(
            matches!(
                discovery(BOTH).resolve(address),
                Err(DiscoveryError::InvalidAddress(_))
            ),
            "{address}"
        );
    }
}

#[test]
fn connection_strings() {
    let discovery = discovery(&[
        ("ConnectionStrings__Orders-Db", "original"),
        ("ConnectionStrings__orders_db", "portable"),
        ("ConnectionStrings__my_cache", "cache"),
        ("CONNECTIONSTRINGS___1st_db", "digit"),
    ]);
    assert_eq!(discovery.connection_string("orders-db"), Some("original"));
    assert_eq!(discovery.connection_string("orders.db"), Some("portable"));
    assert_eq!(discovery.connection_string("My--Cache"), Some("cache"));
    assert_eq!(discovery.connection_string("1st-db"), Some("digit"));
    assert_eq!(discovery.connection_string("missing"), None);
}

#[test]
fn debug_output_holds_no_values() {
    let environment = Environment::from_iter([
        ("ConnectionStrings__db", "secret"),
        ("services__a__http__0", "http://u:secret@h"),
    ]);
    let output = format!("{environment:?} {:?}", ServiceDiscovery::new(&environment));
    assert!(output.contains("ConnectionStrings__db"), "{output}");
    assert!(!output.contains("secret"), "{output}");
}
