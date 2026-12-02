// Single source for facts the page repeats: repo URL, project status and
// install commands. Update `release` and `installMethods` as part of each
// release (see site/README.md).

export const repoUrl = "https://github.com/ayagmar/tomte";

export const release = {
  version: "v0.0.2",
  published: true,
} as const;

// What exists today, what the current release proves, and what later slices add.
// Backticks mark code spans.
export const status = [
  {
    stage: "Now",
    text: `Slice 3 complete on \`main\` (latest release: ${release.version}). Run \`tomte shift rehearse\` before a bounded shift. The scheduler reconciles the task DAG and reserves write paths; the broker checks the full tree diff, including both ends of a rename.`,
  },
  {
    stage: "Verified",
    text: "`ShiftSafety.tla` models the admission rules. Decision deadlines and HostCordon telemetry use a boot-scoped clock. Acknowledging an Incident never releases an unconfirmed scope. High-risk tasks require dual-seat review and trusted CI; a human still lands the change.",
  },
  {
    stage: "Control Room",
    text: "Inspect immutable OutcomeReceipts in the morning. The loopback dashboard replays SSE from the snapshot watermark and authenticates writes, including typed steering for the next turn.",
  },
  {
    stage: "Next (S4)",
    text: "Causal Flight Recorder, a local OTLP GenAI receiver and `tomte seance` for replay, followed by remote QR pairing and notifications.",
  },
] as const;

export interface InstallMethod {
  id: string;
  label: string;
  command: string;
  note: string;
}

// Commands and notes match the S1-11 release pipeline (README.md, install.sh).
export const installMethods: readonly InstallMethod[] = [
  {
    id: "script",
    label: "install.sh",
    command: "curl -fsSL https://raw.githubusercontent.com/ayagmar/tomte/main/install.sh | sh",
    note: "Static binaries into ~/.local/bin, checked against the release SHA256SUMS. Set TOMTE_VERSION or TOMTE_INSTALL_DIR to override.",
  },
  {
    id: "cargo",
    label: "cargo",
    command: "cargo install --locked tomte tomted",
    note: "Builds from crates.io. This route does not create the tm alias.",
  },
  {
    id: "npm",
    label: "npm",
    command: "npm install -g @ayagmar/tomte",
    note: "npm wrapper that downloads the same release binaries.",
  },
];
