use opentelemetry_sdk::Resource;

use crate::discovery::Environment;

/// Describes the service. The SDK adds `OTEL_RESOURCE_ATTRIBUTES`, where Aspire puts the instance
/// id.
pub(super) fn resource(environment: &Environment, fallback: &str) -> Resource {
    let resource = Resource::builder();
    match service_name(environment, fallback) {
        Some(name) => resource.with_service_name(name.to_owned()),
        None => resource,
    }
    .build()
}

/// The name to set, or `None` when the one in `OTEL_RESOURCE_ATTRIBUTES` applies.
///
/// `OTEL_SERVICE_NAME` goes first, as the specification says; the SDK has it the other way round.
fn service_name<'a>(environment: &'a Environment, fallback: &'a str) -> Option<&'a str> {
    let in_attributes = environment
        .get("OTEL_RESOURCE_ATTRIBUTES")
        .is_some_and(|attributes| {
            attributes
                .split(',')
                .filter_map(|attribute| attribute.split_once('='))
                .any(|(key, _)| key.trim() == "service.name")
        });
    environment
        .get("OTEL_SERVICE_NAME")
        .or((!in_attributes).then_some(fallback))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_name_comes_from_its_variable_then_the_attributes_then_the_caller() {
        let named = ("OTEL_SERVICE_NAME", "own");
        let attributes = (
            "OTEL_RESOURCE_ATTRIBUTES",
            "service.instance.id=1, service.name=other",
        );
        let only_instance = ("OTEL_RESOURCE_ATTRIBUTES", "service.instance.id=1");
        for (variables, expected) in [
            (vec![], Some("fallback")),
            (vec![only_instance], Some("fallback")),
            (vec![named], Some("own")),
            (vec![named, attributes], Some("own")),
            (vec![attributes], None),
            (vec![("OTEL_SERVICE_NAME", " ")], Some("fallback")),
        ] {
            let environment = Environment::from_iter(variables);
            assert_eq!(service_name(&environment, "fallback"), expected);
        }
    }
}
