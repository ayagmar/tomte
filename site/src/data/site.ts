// Single source for facts the page repeats: repo URL, project status and
// install commands. Update `release` and `installMethods` as part of each
// release (see site/README.md).

export const repoUrl = "https://github.com/ayagmar/tomte";

export const release = {
  version: "v0.0.1",
  published: false,
} as const;

// What exists today, what v0.0.1 must prove, and what later slices add.
// Backticks mark code spans.
export const status = [
  {
    stage: "Now",
    text: "Early Slice 1. The CLI implements `tomte --version` and nothing else yet.",
  },
  {
    stage: `${release.version} target`,
    text: "A single-task Linux core, verified against 12 crash and reconciliation scenarios on a disposable synthetic Git fixture. A human lands every change.",
  },
  {
    stage: "Later",
    text: "Parallel review and CI lanes (S2), unattended overnight shifts (S3), autonomous landing behind the merge queue (S5).",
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
