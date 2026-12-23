//! Service discovery from the environment variables an Aspire `AppHost` sets.
//!
//! Resolution follows the configuration and pass-through providers of
//! `Microsoft.Extensions.ServiceDiscovery`.

mod environment;
mod request;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use url::Url;

pub use environment::Environment;
use request::Request;

const DEFAULT_ENDPOINT: &str = "default";

/// Why an address could not be resolved.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum DiscoveryError {
    /// The address to resolve is not an absolute URL.
    #[error("the address to resolve is not a valid URL: {0}")]
    InvalidAddress(#[from] url::ParseError),
    /// The variable of an endpoint ends in something other than an index.
    #[error("service '{service}' endpoint '{endpoint}' has the non-numeric index '{index}'")]
    InvalidIndex {
        /// Service name, lowercased.
        service: String,
        /// Endpoint name, lowercased.
        endpoint: String,
        /// The text found in place of the index.
        index: String,
    },
    /// The variable of an endpoint does not hold a URL with a host.
    #[error("service '{service}' endpoint '{endpoint}' has an invalid URL at index {index}")]
    InvalidEndpoint {
        /// Service name, lowercased.
        service: String,
        /// Endpoint name, lowercased.
        endpoint: String,
        /// Index of the variable.
        index: u32,
    },
}

/// Services and connection strings known to the application.
///
/// Names are matched ignoring ASCII case, as .NET configuration keys are. Of variables that differ
/// only in case the last one counts, in the order of their bytes.
#[derive(Clone, Default)]
pub struct ServiceDiscovery {
    /// Service name to endpoint name to index to URL, names lowercased and values not yet
    /// validated: a malformed variable only fails the resolution that needs it.
    services: HashMap<String, HashMap<String, BTreeMap<String, String>>>,
    connection_strings: HashMap<String, String>,
}

impl ServiceDiscovery {
    /// Reads `services__{name}__{endpoint}__{index}` and `ConnectionStrings__{name}`.
    #[must_use]
    pub fn new(environment: &Environment) -> Self {
        let mut discovery = Self::default();
        for (key, value) in environment.iter() {
            let key = key.to_ascii_lowercase();
            if let Some(name) = key.strip_prefix("connectionstrings__") {
                discovery
                    .connection_strings
                    .insert(name.to_owned(), value.to_owned());
            } else if let ["services", service, endpoint, index] =
                key.split("__").collect::<Vec<_>>()[..]
            {
                discovery
                    .services
                    .entry(service.to_owned())
                    .or_default()
                    .entry(endpoint.to_owned())
                    .or_default()
                    .insert(index.to_owned(), value.to_owned());
            }
        }
        discovery
    }

    /// Resolves an address to the first of its endpoints; see [`resolve_all`](Self::resolve_all).
    ///
    /// # Errors
    ///
    /// The same as [`resolve_all`](Self::resolve_all).
    pub fn resolve(&self, address: &str) -> Result<Url, DiscoveryError> {
        let request = Request::parse(address)?;
        match self.endpoints(&request)?.first() {
            Some(endpoint) => request.with_endpoint(endpoint),
            None => request.pass_through(),
        }
    }

    /// Resolves an address to all of its endpoints, in index order; never empty.
    ///
    /// The address is `scheme://service` or `scheme://_endpoint.service`, with an optional path
    /// and query, which are kept. The scheme may list alternatives in order of preference, as in
    /// `https+http://basket`. An address with no matching endpoint is returned as it is, with the
    /// first listed scheme and without the `_endpoint.` prefix.
    ///
    /// Credentials in the URL of an endpoint are dropped, as in .NET; those in the address are kept.
    ///
    /// # Errors
    ///
    /// Fails when the address is not a URL or a variable of the matching endpoint is malformed.
    pub fn resolve_all(&self, address: &str) -> Result<Vec<Url>, DiscoveryError> {
        let request = Request::parse(address)?;
        let endpoints = self.endpoints(&request)?;
        if endpoints.is_empty() {
            return Ok(vec![request.pass_through()?]);
        }
        endpoints
            .iter()
            .map(|endpoint| request.with_endpoint(endpoint))
            .collect()
    }

    /// The connection string of a resource, by the name it has in the `AppHost`.
    ///
    /// Falls back to the portable form of the name, where Aspire replaces the characters
    /// environment variables do not support with `_`.
    #[must_use]
    pub fn connection_string(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.connection_strings
            .get(&name)
            .or_else(|| self.connection_strings.get(&portable_name(&name)))
            .map(String::as_str)
    }

    /// The configured endpoints of the most preferred scheme that has any, in index order.
    fn endpoints(&self, request: &Request) -> Result<Vec<Url>, DiscoveryError> {
        let Some(service) = self.services.get(request.service()) else {
            return Ok(Vec::new());
        };
        // The first endpoint that exists is used even when none of its URLs has a requested
        // scheme: the .NET provider does not go on to the next one either.
        let found = match request.endpoint() {
            Some(name) => service.get_key_value(name),
            None => std::iter::once(DEFAULT_ENDPOINT)
                .chain(request.schemes().iter().map(String::as_str))
                .find_map(|name| service.get_key_value(name)),
        };
        let Some((name, values)) = found else {
            return Ok(Vec::new());
        };

        let mut urls = parse_endpoint(request.service(), name, values)?;
        let preferred = request
            .schemes()
            .iter()
            .find(|scheme| urls.iter().any(|url| url.scheme() == scheme.as_str()));
        urls.retain(|url| preferred.is_some_and(|scheme| url.scheme() == scheme));
        Ok(urls)
    }
}

/// Shows only the service names: URLs and connection strings may hold credentials.
impl fmt::Debug for ServiceDiscovery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceDiscovery")
            .field("services", &self.services.keys())
            .finish_non_exhaustive()
    }
}

fn parse_endpoint(
    service: &str,
    endpoint: &str,
    values: &BTreeMap<String, String>,
) -> Result<Vec<Url>, DiscoveryError> {
    let mut urls = Vec::with_capacity(values.len());
    for (index, value) in values {
        let index: u32 = index.parse().map_err(|_| DiscoveryError::InvalidIndex {
            service: service.to_owned(),
            endpoint: endpoint.to_owned(),
            index: index.clone(),
        })?;
        let url = Url::parse(value)
            .ok()
            .filter(Url::has_host)
            .ok_or_else(|| DiscoveryError::InvalidEndpoint {
                service: service.to_owned(),
                endpoint: endpoint.to_owned(),
                index,
            })?;
        urls.push((index, url));
    }
    urls.sort_by_key(|(index, _)| *index);
    Ok(urls.into_iter().map(|(_, url)| url).collect())
}

/// Mirrors Aspire's `EnvironmentVariableNameEncoder.EncodeConnectionStringName`: a leading digit
/// gets a `_` prefix, and runs of `_` collapse because `__` separates .NET configuration levels.
fn portable_name(name: &str) -> String {
    let mut portable = String::with_capacity(name.len() + 1);
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        portable.push('_');
    }
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            portable.push(c);
        } else if !portable.ends_with('_') {
            portable.push('_');
        }
    }
    portable
}
