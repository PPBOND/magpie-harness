use anyhow::Result;
#[cfg(windows)]
use anyhow::{Context, ensure};
use serde_json::Value;

#[cfg(windows)]
pub async fn run(cwd: &str, input: &Value) -> Result<String> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use rmcp::transport::child_process::process_wrap::tokio as wrap;
    use std::{path::PathBuf, process::Stdio, time::Duration};

    let text = input["command"]
        .as_str()
        .context("Missing PowerShell command")?;
    ensure!(!text.trim().is_empty(), "Empty PowerShell command");
    let mut code = Vec::new();
    for unit in text.encode_utf16().take(10_001) {
        code.extend_from_slice(&unit.to_le_bytes());
    }
    ensure!(code.len() <= 20_000, "PowerShell command is too long");

    let seconds = if let Some(value) = input.get("timeout") {
        value
            .as_u64()
            .filter(|n| (1..=1800).contains(n))
            .context("Timeout must be between 1 and 1800 seconds")?
    } else {
        300
    };
    let store = std::env::var_os("LOCALAPPDATA").map(|dir| {
        PathBuf::from(dir).join("Microsoft/WindowsApps/Microsoft.PowerShell_8wekyb3d8bbwe/pwsh.exe")
    });
    let executable = store
        .filter(|path| path.is_file())
        .or_else(|| which::which_global("pwsh.exe").ok())
        .context("PowerShell 7 (pwsh.exe) is unavailable")?;
    let mut command = tokio::process::Command::new(executable);
    command
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-OutputFormat",
            "Text",
            "-EncodedCommand",
        ])
        .arg(STANDARD.encode(code))
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::mcp::strip_private_env(&mut command);

    let mut command = wrap::CommandWrap::from(command);
    command.wrap(wrap::CreationFlags(0x0800_0000)); // CREATE_NO_WINDOW
    command.wrap(wrap::KillOnDrop);
    command.wrap(wrap::JobObject);
    let mut child = command.spawn().context("Start PowerShell 7")?;
    let stdout = child.stdout().take().context("Missing PowerShell stdout")?;
    let stderr = child.stderr().take().context("Missing PowerShell stderr")?;
    let (status, out, err) = tokio::time::timeout(Duration::from_secs(seconds), async {
        tokio::try_join!(child.wait(), capture(stdout), capture(stderr))
    })
    .await
    .context("PowerShell command timed out")??;
    let output = format!("PowerShell {status}\n{out}{err}");
    ensure!(status.success(), "{output}");
    Ok(output)
}

#[cfg(windows)]
async fn capture(mut pipe: impl tokio::io::AsyncRead + Unpin) -> std::io::Result<String> {
    use tokio::io::AsyncReadExt;
    const LIMIT: usize = 16 * 1024;
    let mut data = Vec::new();
    (&mut pipe)
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut data)
        .await?;
    let truncated = data.len() > LIMIT;
    data.truncate(LIMIT);
    tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await?;
    let mut text = String::from_utf8_lossy(&data).into_owned();
    if truncated {
        text.push_str("\n[output truncated]\n");
    }
    Ok(text)
}

#[cfg(not(windows))]
pub async fn run(_cwd: &str, _input: &Value) -> Result<String> {
    anyhow::bail!("PowerShell command execution requires Windows")
}
