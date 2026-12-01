# Local dashboard

Build the prototype from a trusted Tomte checkout with Node 24 and pnpm. Set `state_dir` to the directory containing your `tomte.toml`:

```sh
(cd ui && pnpm install --frozen-lockfile && pnpm build)
install -d -m 700 "$state_dir/dashboard-ui"
install -m 600 ui/dist/{index.html,app.css,app.js} "$state_dir/dashboard-ui/"
tomte --home "$state_dir" serve --dashboard
```

Open `http://127.0.0.1:4780` and enter the contents of `dashboard.token` from the state directory. Use `--dashboard 0` to let the OS pick a free port; the daemon prints the address, not the token. `tomted serve` accepts the same flag. Without the flag neither command opens an HTTP listener.

Only the three static UI files are public. Keep `dashboard-ui` under owner control: its JavaScript handles your credential. The UI sends the token as an Authorization header, never a URL parameter or cookie. Locking the dashboard or reloading the page drops the browser session. Restarting the daemon invalidates the old token.

The dashboard reads the `dashboard` subset of `tomte status --offline --json`. A separate read-only SQLite connection samples the task projection once per second. Each SSE event contains a sequence number and the whole snapshot; a reconnect displays current state rather than replaying missed events. During a disconnect the page labels the last snapshot with its receipt time. Use the CLI to inspect journal history or change state.
