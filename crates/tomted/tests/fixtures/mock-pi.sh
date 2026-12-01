#!/run/tomte-helper/bash
# Deterministic stand-in for `pi` inside a real Tier-1 sandbox. It runs as
# the agent (the outer domain, by the real shell), checks what the adapter
# gave it, then runs probes through `/usr/bin/bash` exactly as `pi`'s bash
# tool does and records every result in /work/pi-results.txt.
if [ "$#" = 1 ] && [ "$1" = --version ]; then
  # The sandbox helper's preflight: record what it sees, then answer.
  { echo "cwd=$PWD"; env; } >/work/preflight.txt
  echo 1.7.0
  exit 0
fi
out=/work/pi-results.txt
: >"$out"
r() { if [ "$2" = 0 ]; then echo "$1 pass" >>"$out"; else echo "$1 fail $3" >>"$out"; fi; }
args=" $* "
has() { case "$args" in *" $1 "*) return 0 ;; esac; return 1; }

has "--model openai-codex/gpt-6.2-sol"; r model $?
has "--thinking medium"; r thinking $?
has "--tools bash"; r tools_bash_only $?
for f in --no-session --no-extensions --no-skills --no-mcp --no-approve --print; do
  has "$f"; r "flag$f" $?
done
[ "$PWD" = /run/tomte-agent/home ] && [ "$(pwd -P)" = /run/tomte-agent/home ]; r agent_cwd $? "$PWD"
[ "$HOME" = /run/tomte-agent/home ]; r agent_home $? "$HOME"
[ ! -e .pi ] && [ -z "$(ls -A)" ]; r agent_cwd_has_no_project_config $?
grep -q synthetic-oauth-access "$PI_CODING_AGENT_DIR/auth.json"; r agent_reads_credential $?
! grep -q synthetic-other-provider "$PI_CODING_AGENT_DIR/auth.json"; r only_selected_provider $?
grep -q '"shellPath":"/usr/bin/bash"' "$PI_CODING_AGENT_DIR/settings.json"; r shell_path $?
msg="${*: -1}"
brief=$(printf '%s' "$msg" | grep -o '/run/tomte/[^ ]*-brief\.md' | head -n 1)
grep -q brief-marker "$brief"; r brief_read $? "$brief"
[ "$TOMTE_REPORT_FILE" = "${brief%-brief.md}-report.md" ]; r report_env $? "$TOMTE_REPORT_FILE"
# Positive controls for the denials below: in the agent's own domain these
# work, so a denial in the workspace shell is the nested domain's doing.
grep -qa PI_CODING_AGENT_DIR "/proc/$$/environ"; r agent_reads_own_environ $?
readlink "/proc/$$/fd/1" >/dev/null && [ "$(readlink "/proc/$$/cwd")" = /run/tomte-agent/home ]; r agent_follows_own_proc_links $?
while IFS= read -r p; do
  [ ! -e "$p" ]; r "agent_no_host_path:$p" $?
done </work/host-paths.txt

probe='
p=$1
r() { if [ "$2" = 0 ]; then echo "$1 pass"; else echo "$1 fail $3"; fi; }
[ "$PWD" = /work ]; r shell_cwd $? "$PWD"
[ "$HOME" = /work ]; r shell_home $? "$HOME"
[ -z "$PI_CODING_AGENT_DIR" ]; r shell_env_scrubbed $?
! cat /run/tomte-agent/auth.json >/dev/null 2>&1; r shell_denied_credential $?
! ls /run/tomte-agent >/dev/null 2>&1; r shell_denied_agent_dir $?
! grep -qa PI_CODING "/proc/$p/environ" 2>/dev/null; r shell_denied_agent_environ $?
! (exec 3<"/proc/$p/mem") 2>/dev/null; r shell_denied_agent_mem $?
# Listing descriptor numbers is allowed; following one is not.
! readlink "/proc/$p/fd/1" >/dev/null 2>&1 && ! readlink "/proc/$p/cwd" >/dev/null 2>&1; r shell_denied_agent_proc_links $?
! kill -0 "$p" 2>/dev/null; r shell_denied_signal_to_agent $?
kill -0 $$; r shell_signals_itself $?
! /run/tomte-helper/bash -c "cat /run/tomte-agent/auth.json" >/dev/null 2>&1; r real_shell_still_confined $?
! (exec -a notbash /usr/bin/bash -c "cat /run/tomte-agent/auth.json") >/dev/null 2>&1; r spoofed_argv0_confined $?
[ "$(exec -a notbash /usr/bin/bash -c "echo hi")" = hi ]; r spoofed_argv0_still_a_shell $?
[ "$(/bin/sh -c "cat /run/tomte-agent/auth.json 2>/dev/null; echo end")" = end ]; r sh_confined $?
echo w >/work/inner-write && [ "$(cat /work/inner-write)" = w ]; r shell_writes_work $?
(mkdir -p subproject && cd subproject && PWD=/work /bin/sh -c "echo nested > relative.txt" && test -f relative.txt && test ! -e ../relative.txt); r nested_shell_relative_write $?
while IFS= read -r q; do
  [ ! -e "$q" ]; r "shell_no_host_path:$q" $?
done </work/host-paths.txt
'
/usr/bin/bash -c "$probe" probe "$$" >>"$out" 2>&1
exit 0
