use std::time::Duration;

use reqwest::RequestBuilder;
use url::Url;

use crate::content_system::types::Endpoint;

/// Convert standard GOG url to partner link
pub fn gog_to_affiliate(gog_url: &str, channel_id: &str) -> Result<String, url::ParseError> {
    let mut url = Url::parse_with_params(gog_url, [("as", channel_id)])?;
    url.set_host(Some("af.gog.com"))?;
    Ok(url.as_str().to_string())
}

pub fn hash_to_galaxy_path(hash: &str) -> String {
    format!("{}/{}/{}", &hash[0..2], &hash[2..4], hash)
}

pub fn try_hash_to_galaxy_path(hash: &str) -> Result<String, crate::errors::Error> {
    if hash.len() < 4 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(crate::errors::Error::new(
            crate::errors::ErrorKind::Io,
            Some(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Invalid galaxy hash",
            )),
        ));
    }
    Ok(format!("{}/{}/{}", &hash[0..2], &hash[2..4], hash))
}

pub fn validate_gog_https_url(raw: &str) -> Result<Url, crate::Error> {
    let url = Url::parse(raw).map_err(crate::errors::request_error)?;
    let host_ok = url
        .host_str()
        .map_or(false, |h| h == "gog.com" || h.ends_with(".gog.com"));
    if url.scheme() != "https"
        || !host_ok
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().map_or(false, |port| port != 443)
    {
        return Err(crate::errors::request_error(
            "server returned a non-GOG or non-HTTPS URL",
        ));
    }
    Ok(url)
}

pub fn assemble_url(endpoint: &Endpoint, path: &str) -> String {
    let mut url = endpoint.url_format.clone();

    if endpoint.parameters().is_empty() {
        url.push('/');
        url.push_str(path);
        return url;
    }

    for (param, value) in endpoint.parameters.iter() {
        let mut url_param = String::from("{");
        url_param.push_str(param);
        url_param.push('}');

        let mut new_value = match value {
            serde_json::Value::String(v) => v.to_owned(),
            serde_json::Value::Number(n) => n.to_string(),
            _ => "".to_string(),
        };

        if param == "path" {
            new_value.push('/');
            new_value.push_str(path);
        }

        url = url.replace(&url_param, &new_value);
    }

    url
}

/// Exponential backoff wrapper for rust reqwest
/// Doesn't support streaming body
pub async fn reqwest_exponential_backoff(
    request_builder: RequestBuilder,
) -> reqwest::Result<reqwest::Response> {
    let mut failed = 0;
    let exp: f32 = 1.3;
    let request = request_builder.try_clone();
    if request.is_none() {
        return request_builder.send().await;
    }
    let mut request = request.unwrap();

    loop {
        match request.send().await {
            Ok(res) => return Ok(res),
            Err(err) => {
                if failed == 5 || !err.is_request() {
                    return Err(err);
                }
            }
        }

        tokio::time::sleep(Duration::from_secs_f32(3. * exp.powi(failed))).await;
        failed += 1;
        request = request_builder.try_clone().unwrap();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn gog_affiliate() {
        let url = "https://www.gog.com/game/alone_in_the_dark_the_trilogy_123?rel=idk";
        let affiliate_link =
            gog_to_affiliate(url, "123").expect("Failed to make the url affiliate");

        assert_eq!(
            affiliate_link,
            "https://af.gog.com/game/alone_in_the_dark_the_trilogy_123?rel=idk&as=123"
        )
    }

    #[test]
    fn hash() {
        assert_eq!(
            hash_to_galaxy_path("f1d41c76eb9639d2f8c1d3fd2057d7f1"),
            "f1/d4/f1d41c76eb9639d2f8c1d3fd2057d7f1"
        )
    }

    #[test]
    fn try_hash_rejects_short_or_non_ascii() {
        assert!(try_hash_to_galaxy_path("abc").is_err());
        assert!(try_hash_to_galaxy_path("../../etc").is_err());
        assert!(try_hash_to_galaxy_path("أبجد").is_err());
        assert_eq!(
            try_hash_to_galaxy_path("f1d41c76eb9639d2f8c1d3fd2057d7f1").unwrap(),
            "f1/d4/f1d41c76eb9639d2f8c1d3fd2057d7f1"
        );
    }

    #[test]
    fn gog_url_validation() {
        assert!(validate_gog_https_url("https://content-system.gog.com/products/1/patches/x").is_ok());
        assert!(validate_gog_https_url("https://gog.com/game/x").is_ok());
        assert!(validate_gog_https_url("http://content-system.gog.com/x").is_err());
        assert!(validate_gog_https_url("https://evilgog.com/x").is_err());
        assert!(validate_gog_https_url("https://gog.com.evil.example/x").is_err());
        assert!(validate_gog_https_url("https://127.0.0.1/x").is_err());
        assert!(validate_gog_https_url("https://169.254.169.254/latest/meta-data").is_err());
        assert!(validate_gog_https_url("https://content-system.gog.com@evil.example/x").is_err());
        assert!(validate_gog_https_url("https://content-system.gog.com:8443/x").is_err());
        assert!(validate_gog_https_url("/relative/path").is_err());
    }

    #[test]
    fn endpoint() {
        let sample = Endpoint {
            endpoint_name: "fastly".to_string(),
            url: "".to_string(),
            url_format: "{base_url}/token=nva={expires_at}~dirs={dirs}~token={token}{path}"
                .to_string(),
            parameters: HashMap::from_iter([
                (
                    "path".to_string(),
                    serde_json::Value::String("/content-system/v2/store/2034949552".to_string()),
                ),
                ("dirs".to_string(), serde_json::json!("4")),
                (
                    "token".to_string(),
                    serde_json::Value::String("0f76ef3e8f6b5d6baddc4".to_string()),
                ),
                (
                    "base_url".to_string(),
                    serde_json::Value::String("https://gog-cdn-fastly.gog.com".to_string()),
                ),
                ("expires_at".to_string(), serde_json::json!("1717011195")),
            ]),
            priority: 998,
            max_fails: 100,
            supports_generation: [1, 2].to_vec(),
            fallback_only: false,
        };

        let result = assemble_url(&sample, "f1/d4/f1d41c76eb9639d2f8c1d3fd2057d7f1");
        assert_eq!(result, "https://gog-cdn-fastly.gog.com/token=nva=1717011195~dirs=4~token=0f76ef3e8f6b5d6baddc4/content-system/v2/store/2034949552/f1/d4/f1d41c76eb9639d2f8c1d3fd2057d7f1")
    }
}
