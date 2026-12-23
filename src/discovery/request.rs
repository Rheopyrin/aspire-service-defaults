use url::Url;

use super::DiscoveryError;

/// An address to resolve, taken apart.
pub(super) struct Request<'a> {
    /// Accepted schemes, most preferred first, lowercased.
    schemes: Vec<String>,
    /// Everything after `://`.
    rest: &'a str,
    /// The address under its first scheme.
    url: Url,
    endpoint: Option<String>,
    service: String,
}

impl<'a> Request<'a> {
    pub(super) fn parse(address: &'a str) -> Result<Self, DiscoveryError> {
        let (schemes, rest) = address
            .trim()
            .split_once("://")
            .ok_or(url::ParseError::RelativeUrlWithoutBase)?;
        let schemes: Vec<String> = schemes.split('+').map(str::to_ascii_lowercase).collect();
        // `Url` cannot switch between http(s) and other schemes, `https+http` included, so the
        // scheme is replaced in the text before parsing.
        let first = schemes.first().map_or("", String::as_str);
        let url = Url::parse(&format!("{first}://{rest}"))?;
        let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
        let (endpoint, service) = split_endpoint(&host);
        let (endpoint, service) = (endpoint.map(str::to_owned), service.to_owned());
        Ok(Self {
            schemes,
            rest,
            url,
            endpoint,
            service,
        })
    }

    pub(super) fn schemes(&self) -> &[String] {
        &self.schemes
    }

    pub(super) fn endpoint(&self) -> Option<&str> {
        self.endpoint.as_deref()
    }

    pub(super) fn service(&self) -> &str {
        &self.service
    }

    /// The address itself, for a service that is not configured.
    pub(super) fn pass_through(&self) -> Result<Url, DiscoveryError> {
        let mut url = self.url.clone();
        if self.endpoint.is_some() {
            url.set_host(Some(&self.service))?;
        }
        Ok(url)
    }

    /// The address moved to an endpoint: scheme, host and port come from the endpoint, whose path
    /// goes in front of the requested one. A port in the address gives way to the endpoint's,
    /// also when that is the default of its scheme.
    pub(super) fn with_endpoint(&self, endpoint: &Url) -> Result<Url, DiscoveryError> {
        let mut url = Url::parse(&format!("{}://{}", endpoint.scheme(), self.rest))?;
        url.set_host(endpoint.host_str())?;
        if let Some(port) = endpoint.port_or_known_default() {
            url.set_port(Some(port))
                .map_err(|()| url::ParseError::InvalidPort)?;
        }
        if endpoint.path().len() > 1 {
            let path = format!(
                "{}/{}",
                endpoint.path().trim_end_matches('/'),
                url.path().trim_start_matches('/')
            );
            url.set_path(&path);
        }
        Ok(url)
    }
}

/// Splits `_endpoint.service`; any other host is a service name as a whole.
fn split_endpoint(host: &str) -> (Option<&str>, &str) {
    match host.strip_prefix('_').and_then(|host| host.split_once('.')) {
        Some((endpoint, service)) if !endpoint.is_empty() && !host.ends_with('.') => {
            (Some(endpoint), service)
        }
        _ => (None, host),
    }
}
