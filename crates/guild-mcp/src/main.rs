mod server;

use std::path::{Path, PathBuf};

use guild_hands::hands::HandsConfig;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::server::{DefaultPlatformProvider, McpServer};

const DEFAULT_APP_ID: &str = "dev.guild.mcp";

fn default_token_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_STATE_HOME").filter(|s| !s.is_empty()) {
        return PathBuf::from(dir).join("guild").join("restore-token");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|s| !s.is_empty()) {
        return PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("guild")
            .join("restore-token");
    }
    PathBuf::from(".guild-restore-token")
}

fn xdg_data_home() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_DATA_HOME").filter(|s| !s.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(home) = std::env::var_os("HOME").filter(|s| !s.is_empty()) {
        return PathBuf::from(home).join(".local").join("share");
    }
    PathBuf::from(".local/share")
}

pub(crate) fn write_desktop_entry(
    data_home: &Path,
    app_id: &str,
    exe_path: &Path,
) -> std::io::Result<PathBuf> {
    let apps_dir = data_home.join("applications");
    std::fs::create_dir_all(&apps_dir)?;
    let desktop_path = apps_dir.join(format!("{app_id}.desktop"));
    let content = format!(
        "[Desktop Entry]\nType=Application\nName=Guild MCP\nExec={}\nTerminal=false\nNoDisplay=true\n",
        exe_path.display()
    );
    std::fs::write(&desktop_path, content)?;
    Ok(desktop_path)
}

fn run_setup(app_id: &str) -> Result<(), String> {
    let exe_path = std::env::current_exe().map_err(|e| format!("failed to locate executable: {e}"))?;
    let data_home = xdg_data_home();
    let desktop_path = write_desktop_entry(&data_home, app_id, &exe_path)
        .map_err(|e| format!("failed to write .desktop file: {e}"))?;
    let apps_dir = desktop_path.parent().unwrap_or(data_home.as_path());
    let _ = std::process::Command::new("update-desktop-database")
        .arg(apps_dir)
        .status();

    let snippet = json!({
        "mcpServers": {
            "guild": {
                "command": exe_path.display().to_string(),
                "args": ["--app-id", app_id],
            }
        }
    });
    println!("Installed desktop entry: {}", desktop_path.display());
    println!(
        "\nAdd this to your MCP client config:\n{}",
        serde_json::to_string_pretty(&snippet).unwrap_or_default()
    );
    Ok(())
}

struct CliArgs {
    setup: bool,
    app_id: String,
    token_path: PathBuf,
    max_width_px: u32,
    jpeg_quality: u8,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut setup = false;
    let mut app_id = DEFAULT_APP_ID.to_owned();
    let mut token_path = default_token_path();
    let mut config = HandsConfig::default();

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--setup" => setup = true,
            "--app-id" => {
                app_id = args
                    .next()
                    .ok_or_else(|| "--app-id requires a value".to_owned())?;
            }
            "--token-path" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--token-path requires a value".to_owned())?;
                token_path = PathBuf::from(raw);
            }
            "--max-width" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--max-width requires a value".to_owned())?;
                config.max_width_px = raw
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --max-width value '{raw}'"))?;
            }
            "--jpeg-quality" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--jpeg-quality requires a value".to_owned())?;
                let q = raw
                    .parse::<u8>()
                    .ok()
                    .filter(|v| (1..=100).contains(v))
                    .ok_or_else(|| {
                        format!("invalid --jpeg-quality value '{raw}' (expected 1..=100)")
                    })?;
                config.jpeg_quality = q;
            }
            "-h" | "--help" => {
                eprintln!(
                    "Usage: guild-mcp [--setup] [--app-id ID] [--token-path PATH] [--max-width PX] [--jpeg-quality 1..100]"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
    }

    Ok(CliArgs {
        setup,
        app_id,
        token_path,
        max_width_px: config.max_width_px,
        jpeg_quality: config.jpeg_quality,
    })
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();

    let cli = match parse_args() {
        Ok(c) => c,
        Err(err) => {
            eprintln!("guild-mcp: {err}");
            std::process::exit(2);
        }
    };

    if cli.setup {
        if let Err(err) = run_setup(&cli.app_id) {
            eprintln!("guild-mcp --setup: {err}");
            std::process::exit(1);
        }
        return;
    }

    let config = HandsConfig {
        max_width_px: cli.max_width_px,
        jpeg_quality: cli.jpeg_quality,
        ..HandsConfig::default()
    };

    let cancel = CancellationToken::new();
    let cancel_sig = cancel.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        cancel_sig.cancel();
    });

    let provider = DefaultPlatformProvider::new(cli.app_id, cli.token_path);
    let mut server = McpServer::new(provider, config, cancel);

    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    if let Err(err) = server.run_stdio(stdin, stdout).await {
        tracing::error!("mcp stdio loop failed: {err}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_writes_desktop_file_under_xdg_data_home() {
        let tmp = std::env::temp_dir().join(format!("guild-setup-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let exe = Path::new("/usr/local/bin/guild-mcp");
        let path = write_desktop_entry(&tmp, "dev.guild.mcp", exe).expect("write desktop entry");
        assert_eq!(path, tmp.join("applications/dev.guild.mcp.desktop"));
        let contents = std::fs::read_to_string(&path).expect("read desktop entry");
        assert!(contents.contains("NoDisplay=true"));
        assert!(contents.contains("Exec=/usr/local/bin/guild-mcp"));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
