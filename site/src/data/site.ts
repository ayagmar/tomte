// Single source for facts the page repeats: repo URL, release status and
// install commands.

export const repoUrl = "https://github.com/ayagmar/tomte";

export const release = {
  version: "v0.0.1",
  status: "in progress",
} as const;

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
    command: "npm install -g tomte",
    note: "npm wrapper that downloads the same release binaries.",
  },
];
