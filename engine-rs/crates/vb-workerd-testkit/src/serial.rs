//! Fake serial console: emits the configured boot trail ending in the
//! login prompt the `LOGIN_DETECTOR` oracle (`/login:/`,
//! sandbox/src/core/vm-instance.ts) matches, then stays open like a real
//! console.

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::time::sleep;

use crate::supervisor::Config;

/// Accept serial connections until the supervisor aborts this task.
pub(crate) async fn serve(listener: UnixListener, cfg: Config) {
    while let Ok((stream, _)) = listener.accept().await {
        if session(stream, &cfg).await.is_err() {
            break;
        }
    }
}

async fn session(stream: UnixStream, cfg: &Config) -> std::io::Result<()> {
    let (mut rd, mut wr) = stream.into_split();
    if !cfg.boot_delay.is_zero() {
        sleep(cfg.boot_delay).await;
    }
    for line in &cfg.boot_trail {
        wr.write_all(line.as_bytes()).await?;
    }
    if !cfg.login_after.is_zero() {
        sleep(cfg.login_after).await;
    }
    wr.write_all(cfg.login_prompt.as_bytes()).await?;
    // Console stays open (input is ignored); EOF ends the session.
    let mut buf = [0u8; 4096];
    loop {
        match rd.read(&mut buf).await {
            Ok(0) | Err(_) => return Ok(()),
            Ok(_) => {}
        }
    }
}
