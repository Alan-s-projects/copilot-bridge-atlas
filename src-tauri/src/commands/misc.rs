use serde::Deserialize;
use std::time::Duration;
use tauri::AppHandle;
use tauri_plugin_opener::OpenerExt;

const RELEASES_URL: &str =
    "https://api.github.com/repos/Alan-s-projects/copilot-bridge-atlas/releases";

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
}

fn release_version(tag: &str) -> Option<([u64; 3], &str)> {
    let version = tag.strip_prefix("atlas-")?;
    let components = version
        .split('.')
        .map(str::parse::<u64>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let numbers: [u64; 3] = components.try_into().ok()?;
    Some((numbers, version))
}

// GitHub Latest can be a beta. Look for a published numeric Atlas tag instead.
fn stable_version(releases: &[Release]) -> Option<([u64; 3], &str)> {
    releases
        .iter()
        .filter(|r| !r.draft && !r.prerelease)
        .filter_map(|r| release_version(&r.tag_name))
        .max_by_key(|(numbers, _)| *numbers)
}

#[tauri::command]
pub async fn get_available_release_version() -> Result<Option<String>, String> {
    let client = crate::proxy::http_client::get()?;
    tokio::time::timeout(
        Duration::from_secs(10),
        find_update(&client, RELEASES_URL, env!("CARGO_PKG_VERSION")),
    )
    .await
    .map_err(|_| "Release check timed out".to_string())?
}

async fn find_update(
    client: &reqwest::Client,
    url: &str,
    current: &str,
) -> Result<Option<String>, String> {
    let Some((installed, _)) = release_version(&format!("atlas-{current}")) else {
        return Ok(None);
    };
    // Keep the usual check to one small page. Only continue past beta-only pages.
    const PAGE_SIZE: usize = 10;
    let mut page = 1;
    loop {
        let releases = client
            .get(url)
            .query(&[("per_page", PAGE_SIZE), ("page", page)])
            .header(reqwest::header::USER_AGENT, "copilot-bridge-atlas")
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| format!("Could not check for a new release: {e}"))?
            .json::<Vec<Release>>()
            .await
            .map_err(|e| format!("Could not read releases: {e}"))?;
        if let Some((latest, version)) = stable_version(&releases) {
            return Ok((latest > installed).then(|| version.to_owned()));
        }
        if releases.len() < PAGE_SIZE {
            return Ok(None);
        }
        page += 1;
    }
}

/// Open external link
#[tauri::command]
pub async fn open_external(app: AppHandle, url: String) -> Result<bool, String> {
    let url = if url.starts_with("http://") || url.starts_with("https://") {
        url
    } else {
        format!("https://{url}")
    };

    app.opener()
        .open_url(&url, None::<String>)
        .map_err(|e| format!("Failed to open link: {e}"))?;

    Ok(true)
}

#[tauri::command]
pub async fn copy_text_to_clipboard(text: String) -> Result<bool, String> {
    // Use spawn_blocking to avoid blocking the async runtime
    // Clipboard access can block on some platforms and may have thread/loop constraints
    tokio::task::spawn_blocking(move || {
        let mut clipboard = arboard::Clipboard::new()
            .map_err(|e| format!("Failed to access system clipboard: {e}"))?;
        clipboard
            .set_text(text)
            .map_err(|e| format!("Failed to write to system clipboard: {e}"))?;
        Ok(true)
    })
    .await
    .map_err(|e| format!("Clipboard task execution failed: {e}"))?
}

/// Check for updates
#[tauri::command]
pub async fn check_for_updates(handle: AppHandle) -> Result<bool, String> {
    handle
        .opener()
        .open_url(
            "https://github.com/Alan-s-projects/copilot-bridge-atlas/releases/latest",
            None::<String>,
        )
        .map_err(|e| format!("Failed to open update page: {e}"))?;

    Ok(true)
}

/// Set the Windows title-bar theme.
/// theme: "dark" | "light" | "system"
#[tauri::command]
pub async fn set_window_theme(window: tauri::Window, theme: String) -> Result<(), String> {
    use tauri::Theme;

    let tauri_theme = match theme.as_str() {
        "dark" => Some(Theme::Dark),
        "light" => Some(Theme::Light),
        _ => None, // system default
    };

    window.set_theme(tauri_theme).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_published_numeric_atlas_tags_count() {
        let mut release = Release {
            tag_name: String::new(),
            draft: false,
            prerelease: false,
        };
        for tag in [
            "beta-2026-1217-1405",
            "5.0.6",
            "atlas-5.0.6-rc1",
            "atlas-5.0",
            "atlas-5.0.6.1",
        ] {
            release.tag_name = tag.to_owned();
            assert_eq!(
                stable_version(std::slice::from_ref(&release)),
                None,
                "{tag}"
            );
        }
    }

    #[tokio::test]
    async fn stable_reminders_look_past_a_full_page_of_betas() {
        use axum::{extract::Query, routing::get, Json, Router};
        use serde_json::json;
        use std::collections::HashMap;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/releases", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/releases",
            get(|Query(q): Query<HashMap<String, usize>>| async move {
                let beta =
                    json!({"tag_name":"beta-2026-1217-1405","prerelease":false,"draft":false});
                Json(match q["page"] {
                    1 => vec![beta; q["per_page"]],
                    2 => vec![
                        beta,
                        json!({"tag_name":"atlas-10.0.0","prerelease":false,"draft":true}),
                        json!({"tag_name":"atlas-9.0.0","prerelease":true,"draft":false}),
                        json!({"tag_name":"atlas-8.1.9","prerelease":false,"draft":false}),
                        json!({"tag_name":"atlas-8.1.16","prerelease":false,"draft":false}),
                    ],
                    _ => panic!("must stop at the first page containing a stable release"),
                })
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        assert_eq!(
            find_update(&client, &url, "8.1.9")
                .await
                .unwrap()
                .as_deref(),
            Some("8.1.16")
        );
        for current in ["8.1.16", "8.2.0"] {
            assert_eq!(find_update(&client, &url, current).await.unwrap(), None);
        }
        server.abort();
    }
}
