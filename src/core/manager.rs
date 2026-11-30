use crate::WriterConfig;
use crate::core::ClashConfig;
use crate::core::logger::{get_writer, set_or_update_writer};
use anyhow::Result;
use clash_verge_logger::AsyncLogger;
use compact_str::CompactString;
use flexi_logger::writers::LogWriter;
use flexi_logger::{DeferredNow, Record};
use once_cell::sync::Lazy;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::AsyncBufReadExt;
use tokio::{io::BufReader, process::Command};
use tokio::{process::Child, sync::Mutex};
use tracing::{info, warn};

pub struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            tokio::spawn(async move {
                if let Err(e) = child.kill().await {
                    warn!("Failed to kill child ({:?}): {e}", child.id());
                } else {
                    info!("Successfully killed child ({:?})", child.id());
                }
            });
        } else {
            info!("No running core process found");
        }
    }
}

impl ChildGuard {
    const fn inner(&mut self) -> Option<&mut Child> {
        self.0.as_mut()
    }

    pub async fn stop(&mut self) {
        if let Some(mut child) = self.0.take() {
            if let Err(e) = child.kill().await {
                warn!("Failed to kill child ({:?}): {e}", child.id());
            } else {
                info!("Successfully killed child ({:?})", child.id());
            }
        } else {
            info!("No running core process found");
        }
    }
}

pub struct CoreManager {
    running_child: Arc<Mutex<Option<ChildGuard>>>,
    #[cfg(unix)]
    core_ipc_path: Arc<Mutex<Option<String>>>,
}

impl CoreManager {
    fn new() -> Self {
        CoreManager {
            running_child: Arc::new(Mutex::new(None)),
            #[cfg(unix)]
            core_ipc_path: Arc::new(Mutex::new(None)),
        }
    }

    pub async fn start_core(&self, config: ClashConfig) -> Result<()> {
        let value = self.running_child.lock().await.take();
        if let Some(mut child) = value {
            info!("Core is already running, stopping existing instance");
            child.stop().await;
            LOGGER_MANAGER.clear_logs().await;
        }

        #[cfg(unix)]
        {
            let ipc_path = config.core_config.core_ipc_path.clone();
            if !ipc_path.is_empty() {
                *self.core_ipc_path.lock().await = Some(ipc_path.clone());
                if tokio::fs::symlink_metadata(&ipc_path).await.is_ok()
                    && let Err(e) = tokio::fs::remove_file(&ipc_path).await
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    warn!("Failed to remove stale core socket {:?}: {}", ipc_path, e);
                }
            }
        }

        info!("Starting core with config: {:?}", config);

        let args = vec![
            "-d",
            config.core_config.config_dir.as_str(),
            "-f",
            config.core_config.config_path.as_str(),
            if cfg!(windows) {
                "-ext-ctl-pipe"
            } else {
                "-ext-ctl-unix"
            },
            config.core_config.core_ipc_path.as_str(),
        ];

        let child_guard =
            run_with_logging(&config.core_config.core_path, &args, &config.log_config).await?;

        *self.running_child.lock().await = Some(child_guard);

        Ok(())
    }

    pub async fn stop_core(&self) -> Result<()> {
        info!("Stopping core");
        LOGGER_MANAGER.clear_logs().await;

        let child_guard = self.running_child.lock().await.take();
        if let Some(mut child) = child_guard {
            child.stop().await;
        }

        self.after_stop().await;

        Ok(())
    }

    pub async fn after_stop(&self) {
        #[cfg(unix)]
        {
            use std::path::PathBuf;
            use tokio::fs;

            let target = self
                .core_ipc_path
                .lock()
                .await
                .take()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/tmp/verge/verge-mihomo.sock"));
            info!("Removing socket file {:?}", target);
            if fs::symlink_metadata(&target).await.is_err() {
                info!("{:?} does not exist, no need to remove", target);
            } else {
                match fs::remove_file(&target).await {
                    Ok(_) => info!("Successfully removed {:?}", target),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => warn!("Failed to remove {:?}: {}", target, e),
                }
            }
        }
        LOGGER_MANAGER.clear_logs().await;
    }
}

pub async fn run_with_logging(
    bin_path: &str,
    args: &Vec<&str>,
    writer_config: &WriterConfig,
) -> Result<ChildGuard> {
    set_or_update_writer(writer_config).await?;

    #[cfg(not(unix))]
    let child = Command::new(bin_path)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    #[cfg(unix)]
    let child = unsafe {
        Command::new(bin_path)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .pre_exec(|| {
                platform_lib::umask(0o007);
                Ok(())
            })
            .spawn()?
    };

    let mut child_guard = ChildGuard(Some(child));

    let stdout = child_guard
        .inner()
        .as_mut()
        .and_then(|c| c.stdout.take())
        .unwrap();
    let stderr = child_guard
        .inner()
        .as_mut()
        .and_then(|c| c.stderr.take())
        .unwrap();

    tokio::spawn(async move {
        let mut stdout_reader = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = stdout_reader.next_line().await {
            let message = CompactString::from(line.as_str());
            {
                if let Some(shared_writer) = get_writer() {
                    let w = shared_writer.lock().await;
                    let mut now = DeferredNow::default();
                    let arg = format_args!("{}", line);
                    let record = Record::builder()
                        .args(arg)
                        .level(log::Level::Info)
                        .target("service")
                        .build();
                    let _ = w.write(&mut now, &record);
                }
            }
            LOGGER_MANAGER.append_log(message).await;
        }
    });

    tokio::spawn(async move {
        let mut stderr_reader = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = stderr_reader.next_line().await {
            let message = CompactString::from(line.as_str());
            {
                if let Some(shared_writer) = get_writer() {
                    let w = shared_writer.lock().await;
                    let mut now = DeferredNow::default();
                    let arg = format_args!("{}", line);
                    let record = Record::builder()
                        .args(arg)
                        .level(log::Level::Error)
                        .target("service")
                        .build();
                    let _ = w.write(&mut now, &record);
                }
            }
            LOGGER_MANAGER.append_log(message).await;
        }
    });

    Ok(child_guard)
}

pub static CORE_MANAGER: Lazy<Arc<Mutex<CoreManager>>> =
    Lazy::new(|| Arc::new(Mutex::new(CoreManager::new())));

pub static LOGGER_MANAGER: Lazy<Arc<AsyncLogger>> = Lazy::new(|| Arc::new(AsyncLogger::new()));
