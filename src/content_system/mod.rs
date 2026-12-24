use reqwest::{Client, Url};

use crate::auth::types::Token;
use crate::constants::domains::GOG_CONTENT_SYSTEM;
use crate::errors::request_error;
use crate::utils::reqwest_exponential_backoff;
use types::validate_url_segment;

pub mod dependencies;
#[cfg(feature = "downloader")]
pub mod downloader;
pub mod languages;
pub mod patches;
pub mod secure_link;
#[cfg(test)]
mod tests;
pub mod types;

pub(crate) async fn get_builds(
    client: &Client,
    product_id: &str,
    platform: types::Platform,
    token: Option<Token>,
    password: Option<String>,
) -> Result<types::BuildResponse, crate::Error> {
    validate_url_segment(product_id)?;
    let mut params = vec![
        ("generation".to_string(), "2".to_string()),
        ("_version".to_string(), "2".to_string()),
    ];
    if let Some(passwd) = password {
        params.push(("password".to_string(), passwd));
    }
    let url = format!(
        "{}/products/{}/os/{}/builds",
        GOG_CONTENT_SYSTEM, product_id, platform
    );

    let url = Url::parse_with_params(&url, params).map_err(request_error)?;
    let mut request = client.get(url);
    if let Some(token) = token {
        request = request.bearer_auth(token.access_token());
    }

    let response = reqwest_exponential_backoff(request)
        .await
        .map_err(request_error)?;
    let data = response.json().await.map_err(request_error)?;

    Ok(data)
}

fn eula_urls(
    product_id: &str,
    platform: types::Platform,
    language_code: &str,
) -> Option<(String, String)> {
    validate_url_segment(product_id).ok()?;
    validate_url_segment(language_code).ok()?;
    Some((
        format!(
            "{}/open_link/download?path=content-system/v2/eulas/custom_eula/{}/{}/eula_{}",
            GOG_CONTENT_SYSTEM, product_id, platform, language_code
        ),
        format!(
            "{}/open_link/download?path=content-system/v2/eulas/{}/{}/eula_{}",
            GOG_CONTENT_SYSTEM, product_id, platform, language_code
        ),
    ))
}

/// A utility for checking for available custom EULAs
///
/// language_code of `en-US` should be used as a fallback if
/// another preferred language wasn't found
pub async fn custom_eula(
    client: &Client,
    product_id: &str,
    platform: types::Platform,
    language_code: Option<String>,
) -> Option<String> {
    let language_code = language_code.unwrap_or(String::from("en-US"));
    let Some((custom_eula_url, game_eula_url)) =
        eula_urls(product_id, platform, &language_code)
    else {
        return None;
    };
    let (custom_eula_res, game_eula_res) = tokio::join!(
        client.head(&custom_eula_url).send(),
        client.head(&game_eula_url).send()
    );

    if let Ok(custom_eula_res) = custom_eula_res {
        if custom_eula_res.status().as_u16() == 200 {
            return Some(custom_eula_url);
        }
    }

    if let Ok(game_eula_res) = game_eula_res {
        if game_eula_res.status().as_u16() == 200 {
            return Some(game_eula_url);
        }
    }

    None
}

#[cfg(test)]
mod url_tests {
    use super::eula_urls;
    use super::types::Platform;

    #[test]
    fn eula_urls_validate_segments() {
        let (custom, game) = eula_urls("1207658924", Platform::Windows, "en-US").unwrap();
        assert!(custom.contains("custom_eula/1207658924/windows/eula_en-US"));
        assert!(game.contains("eulas/1207658924/windows/eula_en-US"));
        assert!(eula_urls("123&x=1", Platform::Windows, "en-US").is_none());
        assert!(eula_urls("../123", Platform::Windows, "en-US").is_none());
        assert!(eula_urls("1207658924", Platform::Windows, "en&root=/evil").is_none());
    }
}
