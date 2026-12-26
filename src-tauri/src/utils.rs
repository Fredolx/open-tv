use crate::types::{AppState, Channel, ChannelPreserve};
use crate::{
    log::log,
    m3u, media_type,
    settings::{get_default_record_path, get_settings},
    source_type, sql,
    types::Source,
    xtream,
};
use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Local, Utc};
use directories::ProjectDirs;
use indexmap::IndexMap;
use regex::Regex;
use reqwest::{
    Client,
    header::{HeaderMap, HeaderValue},
};
use serde::Serialize;
use std::{
    collections::HashMap,
    env::{consts::OS, current_exe},
    fs::File,
    path::{Path, PathBuf},
    sync::LazyLock,
};
use tauri::{AppHandle, Emitter, State};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use which::which;

const MACOS_POTENTIAL_PATHS: [&str; 3] = [
    "/opt/local/bin",    // MacPorts
    "/opt/homebrew/bin", // Homebrew on AARCH64 Mac
    "/usr/local/bin",    // Homebrew on AMD64 Mac
];

const DEFAULT_USER_AGENT: &str = "Fred TV";
const REFRESH_CANCELLED: &str = "The refresh was cancelled. Please remove and re-add the source(s) if the drop in channels is expected.";

static ILLEGAL_CHARS_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[<>:"/\\|?*\x00-\x1F]"#).unwrap());
static XTREAM_LIVE_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(/live)?/[^/]+/[^/]+/\d+$").unwrap());

#[cfg(target_os = "linux")]
pub const NVIDIA_FIX_WAYLAND_ENV_VAR: &str = "__NV_DISABLE_EXPLICIT_SYNC";
#[cfg(target_os = "linux")]
pub const NVIDIA_FIX_X11_ENV_VAR: &str = "WEBKIT_DISABLE_DMABUF_RENDERER";
#[cfg(target_os = "linux")]
pub const WAYLAND_ENV_VAR: &str = "WAYLAND_DISPLAY";

pub async fn refresh_source(source: Source) -> Result<()> {
    let id = source.id;
    match source.source_type {
        source_type::M3U => m3u::read_m3u8(source, true)?,
        source_type::M3U_LINK => m3u::get_m3u8_from_link(source, true).await?,
        source_type::XTREAM => xtream::get_xtream(source, true).await?,
        source_type::CUSTOM => {}
        _ => return Err(anyhow!("invalid source_type")),
    }
    if let Some(id) = id {
        sql::update_source_last_updated(id)?;
    }
    Ok(())
}

pub async fn refresh_all() -> Result<()> {
    let sources = sql::get_sources()?;
    let mut errors: Vec<String> = Vec::new();
    for source in sources {
        let name = source.name.clone();
        if let Err(e) = refresh_source(source).await {
            let error = format!("{:?}", e.context(format!("Failed to refresh {name}")));
            log(error.clone());
            errors.push(error);
        }
    }
    if !errors.is_empty() {
        bail!(errors.join("\n\n"));
    }
    Ok(())
}

pub fn check_missing_sections(
    before: &HashMap<u8, usize>,
    after: &HashMap<u8, usize>,
) -> Result<()> {
    for (media_type, name) in media_type::SECTIONS {
        if before.contains_key(&media_type) && !after.contains_key(&media_type) {
            bail!("The provider did not return any {name}. {REFRESH_CANCELLED}");
        }
    }
    Ok(())
}

pub fn check_channel_drop(before: &HashMap<u8, usize>, after: &HashMap<u8, usize>) -> Result<()> {
    let before: usize = before.values().sum();
    let after: usize = after.values().sum();
    if after * 4 < before {
        bail!("The provider only returned {after} channels out of {before}. {REFRESH_CANCELLED}");
    }
    Ok(())
}

pub fn get_local_time(timestamp: i64) -> Result<DateTime<Local>> {
    let datetime = DateTime::<Utc>::from_timestamp(timestamp, 0).context("no time")?;
    Ok(DateTime::<Local>::from(datetime))
}

pub async fn download(
    state: State<'_, Mutex<AppState>>,
    app: AppHandle,
    channel: Channel,
    download_id: &str,
    path: Option<String>,
) -> Result<()> {
    let source_id = channel.source_id.context("no source id provided")?;
    let source = sql::get_source_from_id(source_id)
        .with_context(|| format!("failed to fetch source with id {}", source_id))?;

    _ = handle_max_streams(&source, &state)
        .await
        .map_err(|e| log(format!("{:?}", e)));

    let token = CancellationToken::new();
    _ = insert_play_token(source_id, download_id.to_string(), token.clone(), &state)
        .await
        .map_err(|e| log(format!("{:?}", e)));

    let headers = sql::get_channel_headers_by_id(channel.id.context("no channel id?")?)?;
    let client = Client::builder().danger_accept_invalid_certs(true);
    let mut headers_map = HeaderMap::new();
    if let Some(headers) = headers.as_ref() {
        if let Some(origin) = headers.http_origin.as_ref() {
            headers_map.insert("Origin", HeaderValue::from_str(origin)?);
        }
        if let Some(referrer) = headers.referrer.as_ref() {
            headers_map.insert("Referer", HeaderValue::from_str(referrer)?);
        }
    }
    let user_agent = headers
        .and_then(|f| f.user_agent)
        .or(source.stream_user_agent)
        .unwrap_or_else(|| DEFAULT_USER_AGENT.to_string());
    let client = client
        .user_agent(user_agent)
        .default_headers(headers_map)
        .build()?;
    let url = channel.url.clone().context("no url provided")?;
    let name = channel.name.clone();
    let mut response = client.get(&url).send().await.map_err(|e| e.without_url())?;
    let total_size = response.content_length().unwrap_or(0);
    let mut downloaded = 0;
    let path = match path {
        Some(p) => p,
        None => get_download_path(get_filename(name, url)?)?,
    };
    let mut file = tokio::fs::File::create(&path).await?;
    let mut send_threshold: f64 = 0.1;
    if !response.status().is_success() {
        let error = response.status();
        bail!("Failed to download movie: HTTP {error}")
    }

    let result: Result<()> = loop {
        tokio::select! {
          chunk = response.chunk() => {
               match chunk {
                   Ok(Some(chunk)) => {
                       if let Err(e) = file.write(&chunk).await {
                           break Err(e.into());
                       }
                       downloaded += chunk.len() as u64;
                       if total_size > 0 {
                           let progress: f64 = (downloaded as f64 / total_size as f64) * 100.0;
                           let progress = (progress * 10.0).trunc() / 10.0;
                           if progress > send_threshold {
                               let _ = app.emit(&format!("progress-{}", download_id), progress);
                               send_threshold = progress + 0.1 as f64;
                           }
                       }
                   }
                   Ok(None) => break Ok(()),
                   Err(e) => break Err(e.into()),
               }
          }
          _ = token.cancelled() => {
               break Err(anyhow!("download aborted"));
          }
        }
    };

    _ = remove_from_play_stop(state, &source_id, &download_id.to_string())
        .await
        .map_err(|e| log(format!("{:?}", e)));

    if let Err(e) = &result {
        if e.to_string() == "download aborted" {
            drop(file);
            let _ = tokio::fs::remove_file(path).await;
            bail!("download aborted");
        }
    }
    result
}

pub async fn remove_from_play_stop(
    state: State<'_, Mutex<AppState>>,
    source_id: &i64,
    key: &str,
) -> Result<Option<CancellationToken>> {
    let mut state = state.lock().await;
    let map = state
        .play_stop
        .get_mut(&source_id)
        .context("no indexMap for sourceId")?;
    Ok(map.shift_remove(key))
}

pub async fn handle_max_streams(source: &Source, state: &State<'_, Mutex<AppState>>) -> Result<()> {
    let max_streams = source.max_streams.unwrap_or(1);
    let mut guard = state.lock().await;
    let channels = guard
        .play_stop
        .get_mut(source.id.as_ref().context("no id")?);
    if channels.is_none() {
        return Ok(());
    }
    let channels = channels.context("no channels")?;
    if channels.len() < max_streams.into() {
        return Ok(());
    }
    let (_, token) = channels
        .shift_remove_index(0)
        .context("failed to remove channel from indexMap")?;
    token.cancel();
    Ok(())
}

pub async fn insert_play_token(
    source_id: i64,
    key: String,
    token: CancellationToken,
    state: &State<'_, Mutex<AppState>>,
) -> Result<()> {
    let mut guard = state.lock().await;
    if guard.play_stop.get(&source_id).is_none() {
        guard
            .play_stop
            .insert(source_id, IndexMap::<String, CancellationToken>::new());
    }
    let map = guard
        .play_stop
        .get_mut(&source_id)
        .context("no indexMap found")?;
    map.insert(key, token);
    Ok(())
}

fn get_filename(channel_name: String, url: String) -> Result<String> {
    let extension = get_extension(url);
    let channel_name = sanitize(channel_name);
    let filename = format!("{channel_name}.{extension}").to_string();
    Ok(filename)
}

fn get_extension(url: String) -> String {
    let path = url.split('?').next().unwrap_or_default();
    path.rsplit('.')
        .next()
        .filter(|ext| !ext.contains('/') && *ext != "php")
        .unwrap_or("mp4")
        .to_string()
}

pub fn sanitize(str: String) -> String {
    ILLEGAL_CHARS_REGEX.replace_all(&str, "").to_string()
}

fn get_download_path(file_name: String) -> Result<String> {
    let settings = get_settings()?;
    let path = match settings.recording_path {
        Some(path) => path,
        None => get_default_record_path()?,
    };
    let mut path = Path::new(&path).to_path_buf();
    path.push(file_name);
    Ok(path.to_string_lossy().to_string())
}
pub fn get_bin(bin: &str) -> String {
    if OS == "linux" || which(bin).is_ok() {
        return bin.to_string();
    } else if OS == "macos" {
        return find_macos_bin(bin);
    }
    return get_bin_from_deps(bin);
}

fn get_bin_from_deps(bin: &str) -> String {
    let mut path = current_exe().unwrap();
    path.pop();
    path.push("deps");
    path.push(bin);
    return path.to_string_lossy().to_string();
}

pub fn find_macos_bin(bin: &str) -> String {
    return MACOS_POTENTIAL_PATHS
        .iter()
        .map(|path| {
            let mut path = Path::new(path).to_path_buf();
            path.push(bin);
            return path;
        })
        .find(|path| path.exists())
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| {
            log(format!("Could not find {} on MacOS host", bin));
            return bin.to_string();
        });
}

pub fn serialize_to_file<T: Serialize>(obj: T, path: String) -> Result<()> {
    let data = serde_json::to_string(&obj)?;
    std::fs::write(path, data)?;
    Ok(())
}

pub fn backup_favs(source_id: i64, path: String) -> Result<()> {
    sql::do_tx(|tx| {
        let preserve = sql::get_preserve(tx, source_id)?;
        serialize_to_file(preserve, path)?;
        Ok(())
    })?;
    Ok(())
}

pub fn restore_favs(source_id: i64, path: String) -> Result<()> {
    let data = std::fs::read_to_string(path)?;
    let preserve: Vec<ChannelPreserve> = serde_json::from_str(&data)?;
    sql::do_tx(|tx| {
        sql::restore_preserve(tx, source_id, preserve)?;
        Ok(())
    })?;
    Ok(())
}

pub fn is_container() -> bool {
    std::env::var("container").is_ok()
}

pub fn is_ts_stream(url: &str, source_url: Option<&str>) -> bool {
    let Ok(url) = url::Url::parse(url) else {
        return false;
    };
    let path = url.path().to_lowercase();
    let query = url.query().unwrap_or_default().to_lowercase();
    let source_url = source_url.unwrap_or_default();
    if path.ends_with(".m3u8")
        || query.contains("m3u8")
        || query.contains("output=hls")
        || query.contains("output_format=hls")
        || source_url.contains("output=m3u8")
        || source_url.contains("output=hls")
    {
        return false;
    }
    path.ends_with(".ts")
        || XTREAM_LIVE_REGEX.is_match(&path)
        || source_url.contains("output=ts")
        || source_url.contains("output=mpegts")
}

pub fn create_nuke_request() -> Result<()> {
    let path = get_nuke_path()?;
    std::fs::create_dir_all(path.parent().context("no parent dir")?)?;
    File::create(path)?;
    Ok(())
}

fn get_nuke_path() -> Result<PathBuf> {
    let path = ProjectDirs::from("dev", "fredol", "open-tv").context("project dir not found")?;
    let path = path.cache_dir();
    let path = path.join("nuke.txt");
    Ok(path)
}

pub fn check_nuke() -> Result<()> {
    let path = get_nuke_path()?;
    if !path.exists() {
        return Ok(());
    }
    std::fs::remove_file(path)?;
    let path = ProjectDirs::from("dev", "fredol", "open-tv").context("project dir not found")?;
    let path = path.data_dir();
    let path = path.join(sql::DB_NAME);
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

pub fn get_user_agent_from_source(source: &Source) -> Result<String> {
    let user_agent: &str = source
        .user_agent
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(DEFAULT_USER_AGENT);
    Ok(user_agent.to_string())
}

#[cfg(test)]
mod test_utils {
    use std::collections::HashMap;

    use super::{
        check_channel_drop, check_missing_sections, get_extension, is_ts_stream, sanitize,
    };
    use crate::media_type::{LIVESTREAM, MOVIE};

    #[test]
    fn test_partial_refresh() {
        let full = HashMap::from([(LIVESTREAM, 50), (MOVIE, 50)]);
        let live_only = HashMap::from([(LIVESTREAM, 50)]);
        let tiny = HashMap::from([(LIVESTREAM, 12), (MOVIE, 12)]);
        assert!(check_missing_sections(&live_only, &full).is_ok());
        assert!(check_missing_sections(&full, &live_only).is_err());
        assert!(check_channel_drop(&full, &live_only).is_ok());
        assert!(check_channel_drop(&full, &tiny).is_err());
    }

    #[test]
    fn test_get_extension() {
        for (url, expected) in [
            ("http://a.b/movie/u/p/1.mkv", "mkv"),
            ("http://a.b/1.mkv?token=a.b", "mkv"),
            ("http://a.b/movie/u/p/1", "mp4"),
            ("http://a.b/movie.php?id=1", "mp4"),
        ] {
            assert_eq!(get_extension(url.to_string()), expected);
        }
    }

    #[test]
    fn test_is_ts_stream() {
        let ts = Some("http://a.b/get.php?username=u&password=p&output=ts");
        let hls = Some("http://a.b/get.php?username=u&password=p&output=m3u8");
        assert!(is_ts_stream("http://a.b/live/u/p/1.ts", None));
        assert!(is_ts_stream("http://a.b:80/u/p/1", None));
        assert!(is_ts_stream("http://a.b/live/u/p/1", None));
        assert!(is_ts_stream("http://a.b/play/token", ts));
        assert!(is_ts_stream("http://a.b/play/1.mp4?a=b", ts));
        assert!(!is_ts_stream("http://a.b/play/token", hls));
        assert!(!is_ts_stream("http://a.b/live/u/p/1", hls));
        assert!(!is_ts_stream("http://a.b/play/token", None));
        assert!(!is_ts_stream("http://a.b/u/p/1.m3u8", ts));
        assert!(!is_ts_stream("http://a.b/u/p/1?output_format=hls", None));
        assert!(!is_ts_stream("http://a.b/u/p/1?output=hls", None));
        assert!(is_ts_stream("http://a.b/u/p/1?token=hls1", None));
        assert!(!is_ts_stream("http://a.b/u/p/1?output_format=m3u8", ts));
    }

    #[test]
    fn test_sanitize() {
        assert_eq!(
            "SuperShow Who will win the million".to_string(),
            sanitize("SuperShow: Who will win the million?".to_string())
        );
    }
}
