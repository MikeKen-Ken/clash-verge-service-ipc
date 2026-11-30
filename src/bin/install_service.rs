#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn main() {
    panic!("This program is not intended to run on this platform.");
}

use anyhow::Error;

#[cfg(any(target_os = "macos", test))]
const MACOS_SERVICE_ID: &str = "io.github.clash-verge-rev.clash-verge-rev.service";

#[cfg(any(target_os = "macos", test))]
fn launchd_service_target() -> String {
    format!("system/{MACOS_SERVICE_ID}")
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, PartialEq, Eq)]
enum LaunchdInstallPlan {
    SkipBootout,
    Bootout,
}

#[cfg(any(target_os = "macos", test))]
fn is_launchd_not_found(exit_code: Option<i32>, diagnostic: &str) -> bool {
    let lower = diagnostic.to_ascii_lowercase();
    match exit_code {
        Some(113) | Some(3) => true,
        Some(code) if code != 0 => {
            lower.contains("could not find service") || lower.contains("no such process")
        }
        _ => false,
    }
}

#[cfg(any(target_os = "macos", test))]
fn should_retry_launchd_bootstrap(exit_code: Option<i32>, diagnostic: &str) -> bool {
    let lower = diagnostic.to_ascii_lowercase();
    matches!(exit_code, Some(5) | Some(36))
        || lower.contains("input/output error")
        || lower.contains("operation now in progress")
}

#[cfg(any(target_os = "macos", test))]
fn is_launchd_already_loaded(exit_code: Option<i32>, diagnostic: &str) -> bool {
    let lower = diagnostic.to_ascii_lowercase();
    exit_code == Some(37)
        || lower.contains("service already loaded")
        || lower.contains("already bootstrapped")
}

#[cfg(any(target_os = "macos", test))]
fn classify_launchd_service_probe(
    exit_code: Option<i32>,
    diagnostic: &str,
) -> Result<LaunchdInstallPlan, Error> {
    match exit_code {
        Some(0) => Ok(LaunchdInstallPlan::Bootout),
        _ if is_launchd_not_found(exit_code, diagnostic) => Ok(LaunchdInstallPlan::SkipBootout),
        _ => Err(anyhow::anyhow!(
            "Unexpected launchctl service probe result (exit code: {:?}): {}",
            exit_code,
            diagnostic
        )),
    }
}

#[cfg(target_os = "macos")]
fn probe_launchd_service(debug: bool) -> Result<LaunchdInstallPlan, Error> {
    let target = launchd_service_target();
    if debug {
        println!("Executing: launchctl print {target}");
    }

    let output = std::process::Command::new("launchctl")
        .args(["print", &target])
        .output()
        .map_err(|e| anyhow::anyhow!("Failed to probe launchd service: {}", e))?;
    let diagnostic = format!(
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    classify_launchd_service_probe(output.status.code(), &diagnostic)
}

#[cfg(unix)]
fn env_u32(key: &str) -> Option<u32> {
    std::env::var(key).ok()?.parse().ok()
}

#[cfg(unix)]
fn resolve_service_group_name() -> String {
    use nix::unistd::{Gid, Group, Uid, User};

    if let Some(gid) = env_u32("CLASH_VERGE_SERVICE_GID")
        && let Ok(Some(group)) = Group::from_gid(Gid::from_raw(gid))
    {
        return group.name;
    }

    if let Some(uid) = env_u32("SUDO_UID").or_else(|| env_u32("PKEXEC_UID"))
        && let Ok(Some(user)) = User::from_uid(Uid::from_raw(uid))
        && let Ok(Some(group)) = Group::from_gid(user.gid)
    {
        return group.name;
    }

    if let Some(gid) = env_u32("SUDO_GID")
        && let Ok(Some(group)) = Group::from_gid(Gid::from_raw(gid))
    {
        return group.name;
    }

    panic!("Please use sudo or pkexec to install service.");
}

#[cfg(target_os = "macos")]
fn remove_stale_socket(path: &str, debug: bool) {
    if std::fs::symlink_metadata(path).is_ok() {
        match std::fs::remove_file(path) {
            Ok(()) => {
                if debug {
                    println!("Removed stale IPC socket: {path}");
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                eprintln!("Warning: failed to remove stale IPC socket {path}: {e}");
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn bootout_launchd_service(plist_file: &str, debug: bool) -> Result<(), Error> {
    let target = launchd_service_target();
    if debug {
        println!("Executing: launchctl bootout {target}");
    }

    let output = std::process::Command::new("launchctl")
        .args(["bootout", &target])
        .output()
        .map_err(|e| anyhow::anyhow!("Failed to execute 'launchctl bootout {target}': {e}"))?;

    if !output.status.success() {
        let diag = format!(
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if !is_launchd_not_found(output.status.code(), &diag) {
            if debug {
                println!(
                    "launchctl bootout {target} returned {:?}, falling back to plist bootout",
                    output.status.code()
                );
            }
            if let Err(plist_err) = run_command("launchctl", &["bootout", "system", plist_file], debug)
                && !is_launchd_not_found(None, &plist_err.to_string())
            {
                return Err(plist_err);
            }
        }
    }

    // launchd bootout can tear down asynchronously; wait until the job disappears before bootstrapping again.
    for _ in 0..30 {
        match probe_launchd_service(false) {
            Ok(LaunchdInstallPlan::SkipBootout) => return Ok(()),
            Ok(LaunchdInstallPlan::Bootout) => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => return Err(e),
        }
    }

    Err(anyhow::anyhow!(
        "Timed out waiting for launchd service {target} to unload"
    ))
}

#[cfg(target_os = "macos")]
fn bootstrap_launchd_service(plist_file: &str, debug: bool) -> Result<(), Error> {
    const MAX_ATTEMPTS: usize = 5;

    for attempt in 1..=MAX_ATTEMPTS {
        if debug {
            println!("Executing (attempt {attempt}/{MAX_ATTEMPTS}): launchctl bootstrap system {plist_file}");
        }

        let output = std::process::Command::new("launchctl")
            .args(["bootstrap", "system", plist_file])
            .output()
            .map_err(|e| anyhow::anyhow!("Failed to execute 'launchctl bootstrap': {e}"))?;

        if output.status.success() {
            return Ok(());
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let diag = format!("stdout: {stdout}\nstderr: {stderr}");

        if is_launchd_already_loaded(output.status.code(), &diag) {
            if debug {
                println!("launchd service already loaded, continuing to kickstart");
            }
            return Ok(());
        }

        if attempt < MAX_ATTEMPTS && should_retry_launchd_bootstrap(output.status.code(), &diag) {
            if debug {
                eprintln!(
                    "launchctl bootstrap transient failure (attempt {attempt}/{MAX_ATTEMPTS}, status: {}): {diag}",
                    output.status
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
            continue;
        }

        return Err(anyhow::anyhow!(
            "Command \'launchctl bootstrap system {plist_file}\' failed (status: {}):\n{diag}",
            output.status
        ));
    }

    unreachable!("bootstrap loop always returns on success or final attempt")
}

#[cfg(target_os = "macos")]
fn main() -> Result<(), Error> {
    use std::env;
    use std::fs::File;
    use std::io::Write;
    use std::path::Path;

    let debug = env::args().any(|arg| arg == "--debug");
    let launchd_install_plan = probe_launchd_service(debug)?;
    let _ = uninstall_old_service();

    let plist_file =
        "/Library/LaunchDaemons/io.github.clash-verge-rev.clash-verge-rev.service.plist";

    let service_binary_path = env::current_exe()
        .unwrap()
        .with_file_name("clash-verge-service");

    if !service_binary_path.exists() {
        return Err(anyhow::anyhow!("clash-verge-service binary not found"));
    }

    // 定义 bundle 路径
    let bundle_path =
        "/Library/PrivilegedHelperTools/io.github.clash-verge-rev.clash-verge-rev.service.bundle";
    let contents_path = format!("{}/Contents", bundle_path);
    let macos_path = format!("{}/MacOS", contents_path);

    // A running mismatched service must be stopped before its executable is
    // replaced. Unexpected launchd failures are fatal; only a missing service
    // is a valid first-install condition.
    if launchd_install_plan == LaunchdInstallPlan::Bootout {
        bootout_launchd_service(plist_file, debug)?;
    }

    // 清理可能残留的旧 IPC socket，避免新服务监听或客户端探测误判
    remove_stale_socket(clash_verge_service_ipc::IPC_PATH, debug);

    // 创建 bundle 目录结构
    std::fs::create_dir_all(&macos_path)
        .map_err(|e| anyhow::anyhow!("Failed to create bundle directories: {}", e))?;

    // 先写入临时文件再 rename 替换目标路径，确保产生新的 APFS inode，
    // 避免覆盖旧文件复用 inode 触发 macOS AMFI vnode 代码签名缓存失效 (SIGKILL / CS_INVALID)。
    let target_binary_path = format!("{}/clash-verge-service", macos_path);
    let staged_binary_path = format!("{}/clash-verge-service.new", macos_path);
    let _ = std::fs::remove_file(&staged_binary_path);
    std::fs::copy(&service_binary_path, &staged_binary_path)
        .map_err(|e| anyhow::anyhow!("Failed to stage service file: {}", e))?;

    // 清除可能从下载/解压继承的 quarantine 扩展属性
    let _ = run_command(
        "/usr/bin/xattr",
        &["-d", "com.apple.quarantine", &staged_binary_path],
        debug,
    );

    // 设置新二进制文件权限后原子替换
    run_command("chmod", &["544", &staged_binary_path], debug)?;
    run_command("chown", &["root:wheel", &staged_binary_path], debug)?;
    std::fs::rename(&staged_binary_path, &target_binary_path)
        .map_err(|e| anyhow::anyhow!("Failed to install staged service file: {}", e))?;

    // 创建并写入 Info.plist
    let info_plist_path = format!("{}/Info.plist", contents_path);
    let info_plist_content = include_str!("../../resources/info.plist.tmpl");

    std::fs::write(&info_plist_path, info_plist_content)
        .map_err(|e| anyhow::anyhow!("Failed to write Info.plist: {}", e))?;

    // 创建 LaunchDaemons 目录（如果不存在）
    let plist_dir = Path::new("/Library/LaunchDaemons");
    if !plist_dir.exists() {
        std::fs::create_dir(plist_dir)
            .map_err(|e| anyhow::anyhow!("Failed to create plist directory: {}", e))?;
    }

    // 创建并写入 launchd plist
    let plist_file = Path::new(plist_file);

    let launchd_plist_content = format!(
        include_str!("../../resources/launchd.plist.tmpl"),
        group_name = resolve_service_group_name()
    );

    File::create(plist_file)
        .and_then(|mut file| file.write_all(launchd_plist_content.as_bytes()))
        .map_err(|e| anyhow::anyhow!("Failed to write plist file: {}", e))?;

    // 设置权限
    // 设置 LaunchDaemons plist 权限
    run_command("chmod", &["644", plist_file.to_str().unwrap()], debug)?;
    run_command(
        "chown",
        &["root:wheel", plist_file.to_str().unwrap()],
        debug,
    )?;

    // 设置 bundle 目录及其内容的权限
    run_command("chmod", &["755", bundle_path], debug)?;
    run_command("chown", &["-R", "root:wheel", bundle_path], debug)?;
    let _ = run_command(
        "/usr/bin/xattr",
        &["-dr", "com.apple.quarantine", bundle_path],
        debug,
    );

    // 加载和启动服务，并用 kickstart -k 绕过 launchd 10s throttle 立即拉起新进程
    let target = launchd_service_target();
    run_command("launchctl", &["enable", &target], debug)?;
    bootstrap_launchd_service(plist_file.to_str().unwrap(), debug)?;
    run_command("launchctl", &["kickstart", "-k", &target], debug)?;

    Ok(())
}

#[cfg(target_os = "linux")]
fn main() -> Result<(), Error> {
    const SERVICE_NAME: &str = "clash-verge-service";
    use std::env;
    use std::fs::File;
    use std::io::Write;
    use std::path::Path;

    let debug = env::args().any(|arg| arg == "--debug");

    let service_binary_path = env::current_exe()
        .unwrap()
        .with_file_name("clash-verge-service");

    if !service_binary_path.exists() {
        return Err(anyhow::anyhow!("clash-verge-service binary not found"));
    }

    // Check service status
    let status_output = std::process::Command::new("systemctl")
        .args(["status", &format!("{}.service", SERVICE_NAME), "--no-pager"])
        .output()
        .map_err(|e| anyhow::anyhow!("Failed to check service status: {}", e))?;

    match status_output.status.code() {
        Some(0) => return Ok(()), // Service is running
        Some(1) | Some(2) | Some(3) => {
            run_command(
                "systemctl",
                &["start", &format!("{}.service", SERVICE_NAME)],
                debug,
            )?;
            return Ok(());
        }
        Some(4) => {} // Service not found, continue with installation
        _ => return Err(anyhow::anyhow!("Unexpected systemctl status code")),
    }

    // Create and write unit file
    let unit_file = format!("/etc/systemd/system/{}.service", SERVICE_NAME);
    let unit_file = Path::new(&unit_file);

    let unit_file_content = format!(
        include_str!("../../resources/systemd_service_unit.tmpl"),
        exec_start = service_binary_path.to_str().unwrap(),
        group = resolve_service_group_name()
    );

    File::create(unit_file)
        .and_then(|mut file| file.write_all(unit_file_content.as_bytes()))
        .map_err(|e| anyhow::anyhow!("Failed to write unit file: {}", e))?;

    // Reload and start service
    let _ = run_command("systemctl", &["daemon-reload"], debug);
    let _ = run_command("systemctl", &["enable", SERVICE_NAME, "--now"], debug);

    Ok(())
}

/// install and start the service
#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    use platform_lib::{
        service::{
            ServiceAccess, ServiceErrorControl, ServiceInfo, ServiceStartType, ServiceState,
            ServiceType,
        },
        service_manager::{ServiceManager, ServiceManagerAccess},
    };
    use std::env;
    use std::ffi::{OsStr, OsString};

    let manager_access = ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE;
    let service_manager = ServiceManager::local_computer(None::<&str>, manager_access)?;

    let service_access = ServiceAccess::QUERY_STATUS | ServiceAccess::START;
    if let Ok(service) = service_manager.open_service("clash_verge_service", service_access)
        && let Ok(status) = service.query_status()
    {
        match status.current_state {
            ServiceState::StopPending
            | ServiceState::Stopped
            | ServiceState::PausePending
            | ServiceState::Paused => {
                service.start(&Vec::<&OsStr>::new())?;
            }
            _ => {}
        };

        return Ok(());
    }

    let service_binary_path = env::current_exe()
        .unwrap()
        .with_file_name("clash-verge-service.exe");

    if !service_binary_path.exists() {
        eprintln!("clash-verge-service.exe not found");
        std::process::exit(2);
    }

    let service_info = ServiceInfo {
        name: OsString::from("clash_verge_service"),
        display_name: OsString::from("Clash Verge Service"),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: service_binary_path,
        launch_arguments: vec![],
        dependencies: vec![],
        account_name: None, // run as System
        account_password: None,
    };

    let start_access = ServiceAccess::CHANGE_CONFIG | ServiceAccess::START;
    let service = service_manager.create_service(&service_info, start_access)?;

    service.set_description("Clash Verge Service helps to launch clash core")?;
    service.start(&Vec::<&OsStr>::new())?;

    Ok(())
}

#[cfg(target_os = "macos")]
pub fn uninstall_old_service() -> Result<(), Error> {
    use std::path::Path;

    let target_binary_path = "/Library/PrivilegedHelperTools/io.github.clashverge.helper";
    let plist_file = "/Library/LaunchDaemons/io.github.clashverge.helper.plist";

    // Stop and unload service
    run_command("launchctl", &["stop", "io.github.clashverge.helper"], false)?;
    run_command("launchctl", &["bootout", "system", plist_file], false)?;
    run_command(
        "launchctl",
        &["disable", "system/io.github.clashverge.helper"],
        false,
    )?;

    // Remove files
    if Path::new(plist_file).exists() {
        std::fs::remove_file(plist_file)
            .map_err(|e| anyhow::anyhow!("Failed to remove plist file: {}", e))?;
    }

    if Path::new(target_binary_path).exists() {
        std::fs::remove_file(target_binary_path)
            .map_err(|e| anyhow::anyhow!("Failed to remove service binary: {}", e))?;
    }

    Ok(())
}

pub fn run_command(cmd: &str, args: &[&str], debug: bool) -> Result<(), Error> {
    if debug {
        println!("Executing: {} {}", cmd, args.join(" "));
    }

    let output = std::process::Command::new(cmd)
        .args(args)
        .output()
        .map_err(|e| anyhow::anyhow!("Failed to execute '{}': {}", cmd, e))?;

    if output.status.success() {
        return Ok(());
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    if debug {
        eprintln!(
            "Command failed (status: {}):\nstdout: {}\nstderr: {}",
            output.status, stdout, stderr
        );
    }

    Err(anyhow::anyhow!(
        "Command '{}' failed (status: {}):\nstdout: {}\nstderr: {}",
        cmd,
        output.status,
        stdout,
        stderr
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        LaunchdInstallPlan, classify_launchd_service_probe, is_launchd_already_loaded,
        is_launchd_not_found, launchd_service_target, should_retry_launchd_bootstrap,
    };

    #[test]
    fn launchd_service_target_uses_system_domain() {
        assert_eq!(
            launchd_service_target(),
            "system/io.github.clash-verge-rev.clash-verge-rev.service"
        );
    }

    #[test]
    fn launchd_probe_replaces_a_running_service() {
        assert_eq!(
            classify_launchd_service_probe(Some(0), "loaded").unwrap(),
            LaunchdInstallPlan::Bootout
        );
    }

    #[test]
    fn launchd_probe_accepts_a_missing_service() {
        assert_eq!(
            classify_launchd_service_probe(Some(113), "Could not find service").unwrap(),
            LaunchdInstallPlan::SkipBootout
        );
        assert_eq!(
            classify_launchd_service_probe(Some(3), "No such process").unwrap(),
            LaunchdInstallPlan::SkipBootout
        );
        assert!(is_launchd_not_found(Some(1), "Could not find service \"system/foo\""));
        assert!(!is_launchd_not_found(Some(0), "Could not find service"));
    }

    #[test]
    fn launchd_probe_rejects_unexpected_failures() {
        assert!(classify_launchd_service_probe(Some(1), "permission denied").is_err());
    }

    #[test]
    fn launchd_bootstrap_retry_and_loaded_detection() {
        assert!(should_retry_launchd_bootstrap(Some(5), "Bootstrap failed: 5: Input/output error"));
        assert!(should_retry_launchd_bootstrap(Some(36), "Operation now in progress"));
        assert!(!should_retry_launchd_bootstrap(Some(1), "permission denied"));
        assert!(is_launchd_already_loaded(Some(37), "service already loaded"));
        assert!(is_launchd_already_loaded(Some(1), "Domain already bootstrapped"));
        assert!(!is_launchd_already_loaded(Some(5), "Input/output error"));
    }
}
