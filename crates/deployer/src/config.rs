//! The settings on the server. What may run here is decided in this file and nowhere else.
use std::{env, path::PathBuf};
use temuku_proto::deploy::check;

pub const STATE: &str = "/var/lib/temuku-deployer";

#[derive(Clone)]
pub struct Config {
    pub hub: String,
    pub token: String,
    pub images: Vec<String>,
    /// The folder Traefik watches, and the Docker network it shares with the apps.
    pub routes: PathBuf,
    pub network: String,
    /// The container of Traefik. Empty: the one on that network which publishes the ports of `proxy`.
    pub traefik: String,
    pub cert_resolver: String,
    pub wildcard_resolver: String,
    /// The first one is for http when there are two.
    pub entrypoints: Vec<String>,
    /// Where those entrypoints answer on this server, in any order.
    pub proxy: Vec<Proxy>,
    /// Address and path of the Prometheus metrics of the proxy, when it has them.
    pub metrics: Option<(String, String)>,
    pub state: PathBuf,
    /// `TEMUKU_CLEANUP=weekly`.
    pub weekly_cleanup: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Proxy {
    pub tls: bool,
    pub address: String,
}

fn list(value: &str) -> Vec<String> {
    value.split(',').map(str::trim).filter(|v| !v.is_empty()).map(str::to_string).collect()
}

/// Names of Traefik parts and Docker networks, which end up in a route or a request.
fn word(value: &str) -> bool {
    value.len() <= 100 && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        Self::from(|k| env::var(k).map(|v| v.trim().to_string()).unwrap_or_default())
    }

    fn from(var: impl Fn(&str) -> String) -> Result<Self, String> {
        let or = |k: &str, default: &str| Some(var(k)).filter(|v| !v.is_empty()).unwrap_or(default.into());
        let token = var("TEMUKU_TOKEN");
        if token.is_empty() {
            return Err("TEMUKU_TOKEN is missing. Copy the install command from the hub.".into());
        }
        let images = list(&var("TEMUKU_IMAGES"));
        // A repository allows itself. With /* at the end, the part before it must hold a registry and an owner.
        if let Some(bad) = images.iter().find(|i| !check::allowed(&i.replace("/*", "/x"), i)) {
            return Err(format!("TEMUKU_IMAGES: {bad} is not valid. Use ghcr.io/acme/shop, or ghcr.io/acme/* for everything of one owner."));
        }
        let proxy = list(&or("TEMUKU_PROXY", "http://127.0.0.1:80,https://127.0.0.1:443"))
            .iter()
            .map(|url| {
                let (scheme, address) = url.split_once("://").unwrap_or_default();
                let valid = matches!(scheme, "http" | "https") && address.rsplit_once(':').is_some_and(|(h, p)| !h.is_empty() && p.parse::<u16>().is_ok());
                valid.then(|| Proxy { tls: scheme == "https", address: address.into() }).ok_or(format!("TEMUKU_PROXY: {url} must look like http://127.0.0.1:80"))
            })
            .collect::<Result<_, _>>()?;
        let metrics = Some(var("TEMUKU_METRICS")).filter(|v| !v.is_empty()).map(|url| {
            let (address, path) = url.strip_prefix("http://").and_then(|u| u.split_once('/')).unwrap_or_default();
            let valid = address.rsplit_once(':').is_some_and(|(h, p)| word(h) && !h.is_empty() && p.parse::<u16>().is_ok()) && path.split('/').all(word);
            valid.then(|| (address.to_string(), format!("/{path}"))).ok_or("TEMUKU_METRICS must look like http://127.0.0.1:8082/metrics, or be empty.")
        });
        let config = Self {
            metrics: metrics.transpose()?,
            hub: temuku_link::check_hub(&var("TEMUKU_HUB"), var("TEMUKU_ALLOW_HTTP") == "1")?,
            token,
            images,
            routes: var("TEMUKU_ROUTES").into(),
            network: var("TEMUKU_NETWORK"),
            traefik: var("TEMUKU_TRAEFIK"),
            cert_resolver: var("TEMUKU_CERT_RESOLVER"),
            wildcard_resolver: var("TEMUKU_WILDCARD_RESOLVER"),
            entrypoints: list(&or("TEMUKU_ENTRYPOINTS", "http,https")),
            proxy,
            state: or("TEMUKU_STATE", STATE).into(),
            weekly_cleanup: match var("TEMUKU_CLEANUP").as_str() {
                "weekly" => true,
                "" | "off" => false,
                _ => return Err("TEMUKU_CLEANUP must be weekly or off.".into()),
            },
        };
        if !config.routes.is_absolute() || !config.routes.is_dir() {
            return Err("TEMUKU_ROUTES must be the folder that Traefik watches.".into());
        }
        if config.network.is_empty() || ["host", "none", "bridge", "default"].contains(&config.network.as_str()) {
            return Err("TEMUKU_NETWORK must be the Docker network that Traefik shares with the apps.".into());
        }
        let words = [&config.network, &config.traefik, &config.cert_resolver, &config.wildcard_resolver].into_iter().chain(&config.entrypoints);
        if let Some(bad) = words.into_iter().find(|w| !word(w)) {
            return Err(format!("{bad} is not a valid name of a network, container, resolver or entrypoint."));
        }
        if !(1..=2).contains(&config.entrypoints.len()) {
            return Err("TEMUKU_ENTRYPOINTS must name one entrypoint, or the one for http and the one for https.".into());
        }
        Ok(config)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn config(change: &[(&str, &str)]) -> Result<Config, String> {
        Config::from(|k| {
            let base = [("TEMUKU_HUB", "http://localhost:1"), ("TEMUKU_TOKEN", "tmr_x"), ("TEMUKU_ROUTES", "/tmp"), ("TEMUKU_NETWORK", "coolify"), ("TEMUKU_IMAGES", "ghcr.io/acme/*, r.test/a")];
            change.iter().chain(&base).find(|(n, _)| *n == k).map_or(String::new(), |(_, v)| v.to_string())
        })
    }

    #[test]
    fn a_wrong_setting_stops_the_start() {
        assert_eq!(config(&[]).map(|c| c.images).unwrap(), ["ghcr.io/acme/*", "r.test/a"]);
        assert!(config(&[("TEMUKU_IMAGES", "")]).unwrap().images.is_empty());
        assert!(config(&[("TEMUKU_CLEANUP", "weekly")]).unwrap().weekly_cleanup && !config(&[]).unwrap().weekly_cleanup);
        assert_eq!(config(&[("TEMUKU_METRICS", "http://127.0.0.1:8082/metrics")]).unwrap().metrics, Some(("127.0.0.1:8082".into(), "/metrics".into())));
        assert_eq!(config(&[]).unwrap().metrics, None);
        for (key, bad) in [
            ("TEMUKU_TOKEN", ""),
            ("TEMUKU_HUB", "http://hub.example.com"),
            ("TEMUKU_IMAGES", "*"),
            ("TEMUKU_IMAGES", "ghcr.io/*"),
            ("TEMUKU_IMAGES", "ghcr.io/acme/shop:v1"),
            ("TEMUKU_IMAGES", "ghcr.io/*/shop"),
            ("TEMUKU_IMAGES", "acme/shop"),
            ("TEMUKU_ROUTES", "relative"),
            ("TEMUKU_ROUTES", "/does/not/exist"),
            ("TEMUKU_NETWORK", "host"),
            ("TEMUKU_NETWORK", ""),
            ("TEMUKU_NETWORK", "container:x"),
            ("TEMUKU_TRAEFIK", "../x"),
            ("TEMUKU_CERT_RESOLVER", "a`b"),
            ("TEMUKU_ENTRYPOINTS", "a,b,c"),
            ("TEMUKU_PROXY", "ftp://127.0.0.1:80"),
            ("TEMUKU_PROXY", "http://127.0.0.1"),
            ("TEMUKU_CLEANUP", "daily"),
            ("TEMUKU_METRICS", "127.0.0.1:8082/metrics"),
            ("TEMUKU_METRICS", "http://127.0.0.1/metrics"),
            ("TEMUKU_METRICS", "http://127.0.0.1:8082/a b"),
        ] {
            assert!(config(&[(key, bad)]).is_err(), "{key}={bad}");
        }
    }
}
