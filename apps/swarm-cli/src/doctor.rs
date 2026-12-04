//! Print the engine's installation report as a table or JSON.

use std::io::Write;

use swarm_engine::doctor::{DoctorReport, DoctorStatus};

/// Write the report to the CLI's output.
pub fn print(report: &DoctorReport, json: bool, out: &mut dyn Write) -> anyhow::Result<()> {
    if json {
        writeln!(out, "{}", serde_json::to_string_pretty(report)?)?;
        return Ok(());
    }

    let rows: Vec<_> = report
        .items
        .iter()
        .map(|item| {
            let status = match item.status {
                DoctorStatus::Ok => "ok",
                DoctorStatus::Warn => "warn",
                DoctorStatus::Missing => "missing",
                DoctorStatus::Fail => "fail",
            };
            vec![
                item.name.clone(),
                status.into(),
                item.version.clone().unwrap_or_default(),
                item.detail.clone(),
                item.install_hint.clone(),
            ]
        })
        .collect();
    crate::agent::table(
        out,
        &["TOOL", "STATUS", "VERSION", "DETAIL", "INSTALL"],
        &rows,
    )?;
    writeln!(out, "{} problems", report.problem_count())?;
    Ok(())
}
