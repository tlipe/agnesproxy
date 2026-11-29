use std::process::Command;
use std::time::Duration;
use anyhow::{Context, Result};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

pub fn check_headroom() -> Result<()> {
    let output = Command::new("headroom")
        .arg("--version")
        .output()
        .context("Headroom não encontrado no PATH. Instale com: py -m pip install \"headroom-ai[proxy]\"")?;

    if !output.status.success() {
        anyhow::bail!("Headroom instalado mas não responde corretamente");
    }

    Ok(())
}

pub fn spawn_headroom_via_cmd(proxy_port: u16, headroom_port: u16) -> Result<std::process::Child> {
    let cmd_args = format!(
        "headroom proxy --port {} --openai-api-url http://127.0.0.1:{}/v1",
        headroom_port, proxy_port
    );

    let mut child = Command::new("cmd");
    child.args(&["/c", &cmd_args]);

    #[cfg(target_os = "windows")]
    child.creation_flags(0x08000000);

    let child = child.spawn().context("Falha ao iniciar headroom via cmd")?;

    eprintln!("[HEADROOM] spawned via cmd pid={}", child.id());
    Ok(child)
}

/// Wait until Headroom opens its TCP listener, or report its early exit.
/// This catches missing optional proxy dependencies instead of silently
/// continuing with only the Agnes upstream proxy running.
pub async fn wait_until_ready(child: &mut std::process::Child, port: u16) -> Result<()> {
    let address = format!("127.0.0.1:{port}");

    for _ in 0..60 {
        if let Some(status) = child.try_wait()? {
            anyhow::bail!(
                "Headroom encerrou durante a inicialização ({status}). Instale as dependências do proxy com: py -m pip install \"headroom-ai[proxy]\""
            );
        }

        if tokio::net::TcpStream::connect(address.as_str()).await.is_ok() {
            return Ok(());
        }

        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    let _ = child.kill();
    anyhow::bail!(
        "Headroom não abriu a porta {port} em 30 segundos. Verifique a instalação com: py -m pip install \"headroom-ai[proxy]\""
    );
}
