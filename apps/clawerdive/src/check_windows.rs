use anyhow::Result;

/// Run the read-only Windows diagnostics command.
pub fn run() -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        platform::run()
    }
    #[cfg(not(target_os = "windows"))]
    {
        anyhow::bail!("--check-windows is only supported on Windows (Unsupported)")
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use anyhow::{anyhow, Context, Result};

    use dive_windows::kill_switch::KillSwitchConfig;
    use dive_windows::uia::UiaProvider;
    use dive_windows::win32::{dpi, hook::Win32KillSwitch, uia::Win32UiaProvider, uipi};
    use tokio_util::sync::CancellationToken;

    fn sanitize(text: &str, max_chars: usize) -> String {
        let flattened: String = text
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        let mut chars = flattened.chars();
        let truncated: String = chars.by_ref().take(max_chars).collect();
        if chars.next().is_some() {
            format!("{truncated}...")
        } else {
            truncated
        }
    }

    pub(super) fn run() -> Result<()> {
        dpi::try_enable_per_monitor_v2_dpi()
            .map_err(|error| anyhow!("{error}"))
            .context("failed to enable Per-Monitor V2 DPI awareness")?;
        let desktop = dpi::virtual_desktop_rect()
            .map_err(|error| anyhow!("{error}"))
            .context("failed to read virtual desktop rect")?;
        println!("dpi: Per-Monitor V2 enabled");
        println!(
            "virtual_desktop: left={} top={} width={} height={}",
            desktop.left, desktop.top, desktop.width, desktop.height
        );

        let report = uipi::probe_foreground_integrity()
            .map_err(|error| anyhow!("{error}"))
            .context("failed to probe UIPI integrity levels")?;
        let foreground_rid = report
            .foreground_rid
            .map(|rid| rid.to_string())
            .unwrap_or_else(|| "unknown".to_owned());
        println!(
            "uipi: current_rid={} foreground_rid={} elevated_blocked={} foreground_title=\"{}\"",
            report.current_rid,
            foreground_rid,
            report.elevated_blocked,
            sanitize(&report.foreground_title, 80)
        );

        let provider = Win32UiaProvider;
        let snapshot = provider
            .foreground_tree(150)
            .map_err(|error| anyhow!("{error}"))
            .context("UIA foreground snapshot failed")?;
        println!(
            "uia: elapsed_ms={:.2} under_80ms={} controls={} visited_nodes={} truncated={} timed_out={}",
            snapshot.elapsed_ms,
            snapshot.elapsed_ms < 80.0,
            snapshot.controls.len(),
            snapshot.visited_nodes,
            snapshot.truncated,
            snapshot.timed_out
        );
        for (index, control) in snapshot.controls.iter().take(10).enumerate() {
            println!(
                "  [{index}] type={} name=\"{}\" automation_id=\"{}\" bounds=({}, {}) {}x{} enabled={}",
                control.control_type,
                sanitize(&control.name, 60),
                sanitize(&control.automation_id, 40),
                control.bounds.origin_x,
                control.bounds.origin_y,
                control.bounds.width,
                control.bounds.height,
                control.is_enabled
            );
        }

        let token = CancellationToken::new();
        let kill_switch = Win32KillSwitch::start(KillSwitchConfig::default(), token.clone())
            .map_err(|error| anyhow!("{error}"))
            .context("failed to install kill-switch hooks")?;
        println!(
            "kill_switch: hooks_installed=true armed={} cancelled={}",
            kill_switch.is_armed(),
            token.is_cancelled()
        );
        kill_switch
            .stop()
            .map_err(|error| anyhow!("{error}"))
            .context("failed to stop kill-switch hooks")?;
        println!("kill_switch: stopped=true hook_thread_joined=true");
        Ok(())
    }
}
