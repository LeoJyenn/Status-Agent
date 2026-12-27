//! Remote removal is only available for the running installer-owned instance.
//! No command arguments, paths, service names or scripts are taken from the network.
use super::*;
use crate::config::Config;

pub(crate) fn available(cfg: &Config) -> bool {
    checked(cfg).is_ok()
}

fn checked(cfg: &Config) -> Result<(Installation, Plan)> {
    ensure!(
        cfg.allow_commands
            && !cfg.insecure
            && crate::rpc::endpoint::derive(cfg)?.http_push.scheme() == "https",
        "verified HTTPS required"
    );
    let installation = super::super::load(&cfg.config_path)?;
    reject_unfinished_transaction(&installation)?;
    ensure!(
        super::super::absolute(&std::env::current_exe()?)? == installation.executable,
        "not the running installation"
    );
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&installation.config)?)?;
    ensure!(
        saved["endpoint"] == cfg.endpoint
            && saved["token"] == cfg.token
            && saved["allow_commands"] != false
            && saved["insecure"] != true,
        "configuration changed"
    );
    let name = &installation.service_name;
    ensure!(
        !name.starts_with('-') && name != "." && name != "..",
        "invalid service name"
    );
    let marker = fs::read_to_string(marker_path(&installation.config))?;
    #[cfg(not(windows))]
    let expected = format!(
        "{name}:{}",
        installation
            .install_dir
            .as_deref()
            .unwrap_or(Path::new(""))
            .display()
    );
    #[cfg(windows)]
    let expected = format!("{name}|{}", installation.executable.display());
    ensure!(
        marker
            .trim_start_matches('\u{feff}')
            .trim_end_matches(['\n', '\r'])
            == expected,
        "installation ownership mismatch"
    );
    if let Some(log) = &installation.log_path {
        ensure!(
            *log == installation.config.with_file_name("agent.log")
                || (installation.manager == "openrc"
                    && *log == PathBuf::from(format!("/var/log/{name}.log"))),
            "unexpected log path"
        );
    }
    let plan = plan_for(&installation)?;
    ensure!(
        !matches!(plan.service, Service::Docker),
        "Docker must be removed on its host"
    );
    #[cfg(not(windows))]
    if let Service::Supervisor(manager) = &plan.service {
        let path = match *manager {
            "systemd" => {
                ensure!(
                    ["/bin/systemd-run", "/usr/bin/systemd-run"]
                        .iter()
                        .any(|path| Path::new(path).is_file()),
                    "systemd-run required"
                );
                if installation.scope == Scope::User {
                    user_unit_path(name)?
                } else {
                    PathBuf::from(format!("/etc/systemd/system/{name}.service"))
                }
            }
            "openrc" => PathBuf::from(format!("/etc/init.d/{name}")),
            "supervisord" => PathBuf::from(format!("/etc/supervisor/conf.d/{name}.conf")),
            "s6" => PathBuf::from(format!("/etc/services.d/{name}/run")),
            "launchd" => installation.extra_path.clone().context("missing plist")?,
            _ => bail!("unsupported service manager"),
        };
        let mut service_marker = cron_marker(&installation);
        if *manager == "launchd" {
            service_marker = format!("<!-- {service_marker} -->");
        }
        ensure!(
            fs::read_to_string(path)?
                .lines()
                .any(|line| line == service_marker),
            "unrelated service"
        );
    }
    #[cfg(windows)]
    ensure!(
        matches!(
            plan.service,
            Service::Supervisor("windows-task") | Service::Manual
        ),
        "unsupported service manager"
    );
    Ok((installation, plan))
}

pub(crate) fn preflight(cfg: &Config) -> Result<()> {
    let (installation, _) = checked(cfg)?;
    check_privileges(&installation)
}

pub(crate) fn execute_confirmed(cfg: &Config) -> Result<()> {
    // Revalidate immediately after the server accepts the lease, using the same
    // snapshot for cleanup. A replaced installation is not ours to remove.
    let (installation, plan) = checked(cfg)?;
    check_privileges(&installation)?;
    if matches!(plan.service, Service::Supervisor("systemd")) {
        return handoff(&installation, &plan, true);
    }
    remove_installation(&installation, &plan)
}
