use clap::{Args, Subcommand};
use std::io::{self, Write};
use tomted::control::ShiftCommand;

#[derive(Subcommand)]
pub enum Commands {
    /// Check whether this host can run a bounded unattended shift.
    #[command(subcommand)]
    Shift(Shift),
    /// Answer a pending shift question before its boot-scoped deadline.
    #[command(subcommand)]
    Decision(Decision),
    /// Acknowledge a hazard or resolve it after authoritative settlement.
    #[command(subcommand)]
    Incident(Incident),
    /// Manage individual manual admission blocks.
    #[command(subcommand)]
    Cordon(Cordon),
    /// Read immutable shift outcome receipts.
    #[command(subcommand)]
    Receipt(Receipt),
}
#[derive(Subcommand)]
pub enum Shift {
    /// Start a shift only if the live rehearsal passes.
    Run {
        #[arg(long)]
        max_duration_secs: u64,
        #[arg(long)]
        max_launches: u64,
        #[arg(long)]
        json: bool,
    },
    Rehearse {
        #[arg(long)]
        max_duration_secs: Option<u64>,
        #[arg(long)]
        max_launches: Option<u64>,
        #[arg(long)]
        json: bool,
    },
}
#[derive(Subcommand)]
pub enum Decision {
    Answer {
        decision_id: String,
        #[arg(long)]
        choice: String,
        #[arg(long)]
        rationale: Option<String>,
        #[arg(long)]
        json: bool,
    },
}
#[derive(Subcommand)]
pub enum Incident {
    Ack {
        incident_id: String,
        #[arg(long)]
        note: String,
        #[arg(long)]
        json: bool,
    },
    Resolve {
        incident_id: String,
        #[arg(long)]
        resolution: String,
        #[arg(long)]
        json: bool,
    },
}
#[derive(Args)]
pub struct Cause {
    #[arg(value_parser=["heavy","browser","forge","runtime-claude","runtime-pi","all"])]
    capability: String,
    #[arg(long)]
    cause: String,
    #[arg(long, default_value = "local")]
    host: String,
    #[arg(long)]
    json: bool,
}
#[derive(Subcommand)]
pub enum Cordon {
    Set(Cause),
    Clear(Cause),
}
#[derive(Subcommand)]
pub enum Receipt {
    List {
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        json: bool,
    },
    Show {
        receipt_id: String,
        #[arg(long)]
        json: bool,
    },
}
impl Commands {
    pub fn run(self, config: tomted::Config) -> Result<std::process::ExitCode, tomted::Error> {
        let json = match &self {
            Self::Shift(Shift::Rehearse { json, .. } | Shift::Run { json, .. })
            | Self::Decision(Decision::Answer { json, .. })
            | Self::Incident(Incident::Ack { json, .. } | Incident::Resolve { json, .. })
            | Self::Cordon(Cordon::Set(Cause { json, .. }) | Cordon::Clear(Cause { json, .. }))
            | Self::Receipt(Receipt::List { json, .. } | Receipt::Show { json, .. }) => *json,
        };
        let rehearsal = matches!(self, Self::Shift(Shift::Rehearse { .. }));
        let reply = crate::run::recovery_reply(config, self.into())?;
        let mut out = io::stdout().lock();
        let result = if json {
            writeln!(out, "{reply}")
        } else {
            render(&mut out, &reply)
        }
        .and_then(|()| out.flush());
        if let Err(source) = result
            && source.kind() != io::ErrorKind::BrokenPipe
        {
            return Err(tomted::Error::Io {
                path: "stdout".into(),
                source,
            });
        }
        Ok(
            if rehearsal && reply.get("pass").and_then(serde_json::Value::as_bool) != Some(true) {
                std::process::ExitCode::FAILURE
            } else {
                std::process::ExitCode::SUCCESS
            },
        )
    }
}

fn render(out: &mut impl Write, value: &serde_json::Value) -> io::Result<()> {
    if let Some(checks) = value.get("checks").and_then(serde_json::Value::as_array) {
        for c in checks {
            writeln!(
                out,
                "{} {}: {}",
                if c.get("pass").and_then(serde_json::Value::as_bool) == Some(true) {
                    "PASS"
                } else {
                    "FAIL"
                },
                c.get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("check"),
                c.get("detail")
                    .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned))
                    .unwrap_or_default()
            )?;
        }
        return Ok(());
    }
    match value {
        serde_json::Value::Array(rows) if rows.is_empty() => writeln!(out, "No receipts."),
        serde_json::Value::Array(rows) => rows.iter().try_for_each(|v| render(out, v)),
        serde_json::Value::Object(fields) => {
            for (key, v) in fields {
                match v {
                    serde_json::Value::Object(_) => render(out, v),
                    serde_json::Value::String(s) => writeln!(out, "{key}: {s}"),
                    _ => writeln!(out, "{key}: {v}"),
                }?;
            }
            Ok(())
        }
        v => writeln!(out, "{v}"),
    }
}

impl From<Commands> for tomted::control::RecoveryRequest {
    fn from(command: Commands) -> Self {
        let command = match command {
            Commands::Shift(Shift::Run {
                max_duration_secs,
                max_launches,
                ..
            }) => {
                return Self::StartShift {
                    bounds: tomted::control::ShiftBounds {
                        max_duration_secs: Some(max_duration_secs),
                        max_launches: Some(max_launches),
                    },
                };
            }
            Commands::Shift(Shift::Rehearse {
                max_duration_secs,
                max_launches,
                ..
            }) => {
                return Self::Rehearse {
                    bounds: tomted::control::ShiftBounds {
                        max_duration_secs,
                        max_launches,
                    },
                };
            }
            Commands::Decision(Decision::Answer {
                decision_id,
                choice,
                rationale,
                ..
            }) => ShiftCommand::Answer {
                decision: decision_id,
                choice,
                rationale,
            },
            Commands::Incident(Incident::Ack {
                incident_id, note, ..
            }) => ShiftCommand::Acknowledge {
                incident: incident_id,
                note,
            },
            Commands::Incident(Incident::Resolve {
                incident_id,
                resolution,
                ..
            }) => ShiftCommand::ResolveIncident {
                incident: incident_id,
                resolution,
            },
            Commands::Cordon(Cordon::Set(Cause {
                host,
                capability,
                cause,
                ..
            })) => ShiftCommand::SetCordon {
                host,
                capability,
                cause,
            },
            Commands::Cordon(Cordon::Clear(Cause {
                host,
                capability,
                cause,
                ..
            })) => ShiftCommand::ClearCordon {
                host,
                capability,
                cause,
            },
            Commands::Receipt(Receipt::List { task, .. }) => ShiftCommand::ListReceipts { task },
            Commands::Receipt(Receipt::Show { receipt_id, .. }) => ShiftCommand::ShowReceipt {
                receipt: receipt_id,
            },
        };
        Self::Shift { command }
    }
}
