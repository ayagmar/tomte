use clap::{Args, Subcommand};
use std::io::{self, Write};
use tomted::control::ShiftCommand;

#[derive(Subcommand)]
pub enum Commands {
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
            Self::Decision(Decision::Answer { json, .. })
            | Self::Incident(Incident::Ack { json, .. } | Incident::Resolve { json, .. })
            | Self::Cordon(Cordon::Set(Cause { json, .. }) | Cordon::Clear(Cause { json, .. }))
            | Self::Receipt(Receipt::List { json, .. } | Receipt::Show { json, .. }) => *json,
        };
        let reply = crate::run::recovery_reply(
            config,
            tomted::control::RecoveryRequest::Shift {
                command: self.into(),
            },
        )?;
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
        Ok(std::process::ExitCode::SUCCESS)
    }
}

fn render(out: &mut impl Write, value: &serde_json::Value) -> io::Result<()> {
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

impl From<Commands> for ShiftCommand {
    fn from(command: Commands) -> Self {
        match command {
            Commands::Decision(Decision::Answer {
                decision_id,
                choice,
                rationale,
                ..
            }) => Self::Answer {
                decision: decision_id,
                choice,
                rationale,
            },
            Commands::Incident(Incident::Ack {
                incident_id, note, ..
            }) => Self::Acknowledge {
                incident: incident_id,
                note,
            },
            Commands::Incident(Incident::Resolve {
                incident_id,
                resolution,
                ..
            }) => Self::ResolveIncident {
                incident: incident_id,
                resolution,
            },
            Commands::Cordon(Cordon::Set(Cause {
                host,
                capability,
                cause,
                ..
            })) => Self::SetCordon {
                host,
                capability,
                cause,
            },
            Commands::Cordon(Cordon::Clear(Cause {
                host,
                capability,
                cause,
                ..
            })) => Self::ClearCordon {
                host,
                capability,
                cause,
            },
            Commands::Receipt(Receipt::List { task, .. }) => Self::ListReceipts { task },
            Commands::Receipt(Receipt::Show { receipt_id, .. }) => Self::ShowReceipt {
                receipt: receipt_id,
            },
        }
    }
}
