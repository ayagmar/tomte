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
    text: `Slice 2 complete on \`main\` (latest release ${release.version}). Parallel independent \`pi\` review + trusted Draft CI join, durable pinned-CAS rework, Finish-First scheduler, \`tomte attempt\` controls, and opt-in local Svelte 5 dashboard.`,
  },
  {
    stage: "Verified",
    text: "270+ tests including 47 real Linux Tier-1 sandbox tests, 12 S1 + 11 S2 acceptance scenarios, and TLC-verified IntentJournal + LaunchFencing specs. A human lands every change.",
  },
  {
    stage: "Next (S3)",
    text: "Unattended overnight shifts: multi-task DAG + write-path exclusion, Decision deadlines, Incident & HostCordon thermal/differential cordoning, dual-seat review, and Control Room SSE cursor/Fleet UI.",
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
