# Local dashboard

Build the control room from a trusted Tomte checkout with Node 24 and pnpm. Set `state_dir` to the directory containing your `tomte.toml`:

```sh
(cd ui && pnpm install --frozen-lockfile && pnpm build)
install -d -m 700 "$state_dir/dashboard-ui"
install -m 600 ui/dist/{index.html,app.css,app.js} "$state_dir/dashboard-ui/"
tomte --home "$state_dir" serve --dashboard
```

Open `http://127.0.0.1:4780` and enter the contents of `dashboard.token` from the state directory. Use `--dashboard 0` to let the OS pick a free port; the daemon prints the address, not the token. `tomted serve` accepts the same flag. Without the flag neither command opens an HTTP listener.

Only the three static UI files are public. Keep `dashboard-ui` under owner control: its JavaScript handles your credential. The UI sends the file token once, in the `Authorization` header of a same-origin `POST /auth/session`. It then clears the token field. Snapshot and stream requests use a separate `HttpOnly; SameSite=Strict; Path=/` session cookie. Reloading verifies the tab’s CSRF token against the cookie. If another tab has replaced that cookie, sign in again. **Lock dashboard** keeps the token until the daemon confirms revocation so a failed request can be retried. Restarting the daemon invalidates both credentials.

Browser cookies are scoped to a host, not a port. Use the browser dashboard only if you trust other HTTP services you visit at `127.0.0.1` in that browser profile: they can receive its cookie. To avoid cookies, use the file token as a Bearer header directly on the two API endpoints.

`GET /api/snapshot` reads activity, cordons, telemetry freshness, task dependencies, attempts, decisions, incidents, receipts and queued steering from one WAL snapshot. `epoch` and `cursor` identify its last committed event. Send `Last-Event-ID: epoch:cursor` to `GET /api/events`. Each `delta` names the changed table. Since schema v17, incident inserts and updates also carry `incident: {id, status, version}` as of that cursor. Notes and resolutions are never streamed. Events recorded before the upgrade remain topic-only; replay does not attach a later row to an older cursor. The UI fetches a fresh snapshot on the first invalidation; that snapshot includes changes that arrived in the meantime. A `reset` requires a new snapshot, for example after a restore or a gap in the cursor log.

Writes require the cookie, exact loopback Host and Origin, and the `X-Tomte-CSRF` response header from login. The tab keeps that token in session storage. Send `POST /api/{acknowledge,resolve,clear-cause,answer-decision,steer}` with a JSON body containing `expected_version` and the action fields. Use a fresh `Idempotency-Key` for each action and reuse it if the response is lost. Keys are scoped to the authenticated session: after signing in again, inspect the snapshot before retrying an uncertain action. A `409` means the request conflicted with current state or reused a key for a different request. Review the current snapshot before submitting another action.

Acknowledging an incident records that you saw it. It does not release a resource, settle an unknown outcome or clear a cordon. Steering adds a typed choice and optional untrusted note to one generation’s brief. Registration binds that brief to a Launch. It is consumed only when the sandbox helper confirms that the print-mode runtime drained the complete brief from stdin. That proves receipt, not that the agent followed the note. A terminal attempt, a superseding generation or a failed bound Launch expires undelivered steering. The browser gains no terminal or Launch permissions.

Schema v17 adds incident revisions to the cursor log and opens incidents for previously unconfirmed reaps that still lack absence proof. Older binaries refuse the upgraded database. Back up before upgrading if you need to roll back.

When upgrading a state home from schema v15, review and resubmit any steering still needed for an upcoming turn. Schema v16 retains the v15 audit rows but does not dispatch old notes or treat old registrations as delivery receipts.
