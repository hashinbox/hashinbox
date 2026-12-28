//! A smoke test against a running server: skipped unless `HASHINBOX_URL`
//! is set; with `HASHINBOX_KEY_ID` and `HASHINBOX_SECRET` too, a key's
//! signed session makes a call.
#![cfg(feature = "reqwest")]

use hashinbox_client::middleware::token;
use hashinbox_client::operations::{
    AssetsListRequest, VersionGetRequest, assets_list, version_get,
};
use hashinbox_client::{HttpClient, Issue, Secret};

#[tokio::test]
async fn a_live_server_answers() {
    let Ok(url) = std::env::var("HASHINBOX_URL") else {
        eprintln!("skipped: HASHINBOX_URL is not set");
        return;
    };
    let public = HttpClient::new(&url);
    let version = version_get(&public, VersionGetRequest).await.unwrap();
    assert!(!version.version.is_empty());
    let (Ok(id), Ok(value)) = (
        std::env::var("HASHINBOX_KEY_ID"),
        std::env::var("HASHINBOX_SECRET"),
    ) else {
        return;
    };
    let secret = Secret::parse(id, value).unwrap();
    let signed = secret.issue(Issue::new()).unwrap();
    let client = HttpClient::new(url).with(token(signed.token));
    assets_list(&client, AssetsListRequest).await.unwrap();
}
