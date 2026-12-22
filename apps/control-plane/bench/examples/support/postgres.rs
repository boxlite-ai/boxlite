//! Accept only the dedicated TLS tunnel and disposable probe database names.
use url::Url;

pub type Check<T = ()> = Result<T, &'static str>;

pub struct Tunnel {
    pub url: Url,
    pub database: String,
}

impl Tunnel {
    pub fn from_env() -> Check<Self> {
        Self::parse(&std::env::var("CP_DATABASE_URL").map_err(|_| "missing CP_DATABASE_URL")?)
    }

    fn parse(raw: &str) -> Check<Self> {
        let url = Url::parse(raw).map_err(|_| "invalid CP_DATABASE_URL")?;
        let suffix = url
            .path()
            .strip_prefix("/cp_probe_")
            .ok_or("expected a probe database")?;
        if url.scheme() != "postgres"
            || url.username().is_empty()
            || url.host_str() != Some("127.0.0.1")
            || url.port() != Some(15439)
            || !(8..=32).contains(&suffix.len())
            || !suffix
                .bytes()
                .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
            || url.query() != Some("sslmode=require")
            || url.fragment().is_some()
        {
            return Err("expected isolated TLS tunnel");
        }
        Ok(Self {
            database: url.path()[1..].to_owned(),
            url,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_a_dedicated_name_and_rejects_driver_overrides() {
        let url = "postgres://probe@127.0.0.1:15439/cp_probe_0123abcd?sslmode=require";
        assert_eq!(Tunnel::parse(url).unwrap().database, "cp_probe_0123abcd");
        for bad in [
            url.replace("cp_probe_0123abcd", "dev"),
            url.replace("0123abcd", "staging"),
            url.replace("127.0.0.1", "example.org"),
            url.replace("15439", "5432"),
            url.replace("require", "disable"),
            format!("{url}&host=external"),
            format!("{url}&dbname=dev"),
            format!("{url}&options[search_path]=public"),
        ] {
            assert!(Tunnel::parse(&bad).is_err());
        }
    }
}
