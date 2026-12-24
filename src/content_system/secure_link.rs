use reqwest::Client;
use serde::Deserialize;
use url::Url;

use crate::auth::types::Token;
use crate::constants::domains::GOG_CONTENT_SYSTEM;
use crate::errors::{not_ready_error, request_error, unauthorized_error};
use crate::utils::{assemble_url, reqwest_exponential_backoff, validate_gog_https_url};

use super::types::{validate_url_segment, Endpoint};

#[derive(Deserialize, Debug)]
pub struct SecureLinkResponse {
    #[serde(default)]
    product_id: u32,
    urls: Vec<Endpoint>,
}

fn require_endpoints(
    endpoints: Vec<Endpoint>,
) -> Result<Vec<Endpoint>, crate::Error> {
    let endpoints: Vec<Endpoint> = endpoints
        .into_iter()
        .filter(|endpoint| {
            validate_gog_https_url(&assemble_url(endpoint, "main.bin")).is_ok()
        })
        .collect();
    if endpoints.is_empty() {
        return Err(not_ready_error(
            "secure link returned no endpoints for requested generation",
        ));
    }
    Ok(endpoints)
}

fn secure_link_url(
    version: u8,
    product_id: &str,
    path: &str,
    root: &str,
) -> Result<Url, crate::Error> {
    validate_url_segment(product_id)?;
    let mut url = Url::parse(GOG_CONTENT_SYSTEM).map_err(request_error)?;
    url.path_segments_mut()
        .map_err(|_| not_ready_error("invalid secure link base url"))?
        .extend(["products", product_id, "secure_link"]);
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("_version", "2");
        query.append_pair("path", path);
        if version == 2 {
            query.append_pair("generation", "2");
        } else if version == 1 {
            query.append_pair("type", "depot");
        }
        if !root.is_empty() {
            query.append_pair("root", root);
        }
    }
    Ok(url)
}

pub async fn get_secure_link(
    reqwest_client: &Client,
    version: u8,
    product_id: &str,
    token: &Token,
    path: &str,
    root: &str,
) -> Result<Vec<Endpoint>, crate::Error> {
    let url = secure_link_url(version, product_id, path, root)?;
    let response =
        reqwest_exponential_backoff(reqwest_client.get(url).bearer_auth(token.access_token()))
            .await
            .map_err(request_error)?;

    if response.status().as_u16() == 401 {
        return Err(unauthorized_error());
    }

    let data: SecureLinkResponse = response.json().await.map_err(request_error)?;

    require_endpoints(
        data.urls
            .into_iter()
            .filter(|u| {
                u.supports_generation()
                    .iter()
                    .any(|g| *g == (version as u32))
            })
            .collect(),
    )
}

pub async fn get_dependencies_link(reqwest_client: &Client) -> Result<Vec<Endpoint>, crate::Error> {
    let url = format!(
        "{}/open_link?generation=2&_version=2&path=/dependencies/store/",
        GOG_CONTENT_SYSTEM
    );
    let response = reqwest_exponential_backoff(reqwest_client.get(url))
        .await
        .map_err(request_error)?;

    let data: SecureLinkResponse = response.json().await.map_err(request_error)?;

    require_endpoints(
        data.urls
            .into_iter()
            .filter(|u| u.supports_generation().iter().any(|g| *g == 2))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::require_endpoints;

    #[test]
    fn empty_endpoints_rejected() {
        assert!(require_endpoints(Vec::new()).is_err());
    }

    fn endpoint(base_url: &str) -> super::Endpoint {
        super::Endpoint {
            endpoint_name: "test".to_string(),
            url: String::new(),
            url_format: "{base_url}{path}".to_string(),
            parameters: std::collections::HashMap::from_iter([
                ("base_url".to_string(), serde_json::json!(base_url)),
                (
                    "path".to_string(),
                    serde_json::json!("/content-system/v2/store/1"),
                ),
            ]),
            priority: 1,
            max_fails: 1,
            supports_generation: vec![2],
            fallback_only: false,
        }
    }

    #[test]
    fn non_gog_endpoints_rejected() {
        assert!(require_endpoints(vec![endpoint("http://127.0.0.1")]).is_err());
        assert!(require_endpoints(vec![endpoint("https://gog.com.evil.example")]).is_err());
        assert_eq!(
            require_endpoints(vec![endpoint("https://gog-cdn-fastly.gog.com")])
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn secure_link_url_encodes_query_and_rejects_bad_product() {
        let url =
            super::secure_link_url(1, "1207658924", "/windows/1&root=/evil", "").unwrap();
        assert_eq!(url.path(), "/products/1207658924/secure_link");
        let query = url.query().unwrap();
        assert!(query.contains("path=%2Fwindows%2F1%26root%3D%2Fevil"));
        assert!(query.contains("type=depot"));
        assert!(super::secure_link_url(2, "123?x=1", "/", "").is_err());
        assert!(super::secure_link_url(2, "../123", "/", "").is_err());
        assert!(super::secure_link_url(2, "", "/", "").is_err());
    }
}
