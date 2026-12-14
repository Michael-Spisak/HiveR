# HiveR: system and API guide

For developers who connect an existing app to HiveR. Written from the code on 2026-12-14 (SSO auth, OCR, embeddings).

## Status: read this first

- HiveR is **not deployed**. There is no server URL yet. This guide uses `https://hiver.example.com`.
- Job types: **`ocr`** (see "OCR") and `echo`, a test handler. Other work needs a new job type (see "Add a job type").
- AI chat and embeddings work only after an admin registers a model and places it on a node.
- There is no server install script or tunnel config yet. Only the Linux agent has one (`node-setup.md`).

## The system

```
 Your app ──HTTPS──► Cloudflare ──────tunnel──────► hiver-server ──► PostgreSQL + blob folder
                                                      ▲
                                        agents pull ──┘  (outbound only, run jobs in Docker)
```

- An app sends a **job**: a type name plus typed parameters. It never sends code or commands.
- Agents pull jobs and run one Docker container per attempt, with no network.
- The app polls the job, or gets a webhook.
- Chat and embeddings skip the queue: the server forwards them to a node that holds the model.

## Get access

Apps sign in as themselves with a short-lived token from the SSO. There is no HiveR API key.

1. **In the SSO admin area** add an app and tick **Service client**: allowed audience `hiver`; allowed scopes `hiver:jobs` and, if the app uses AI, `hiver:ai`. Use a separate app from your sign-in app. Keep the client id and secret in your app's secret store.
2. **In HiveR** register that client id (admin, once):

```
hiverctl app create my-app --sso-client-id <client id> --job-type echo
hiverctl app webhook <app id> https://...         # optional
hiverctl app new-webhook-secret <app id>          # required if a webhook URL is set
hiverctl app ai <app id> on                       # only for /v1/ai/*
```

3. **In your app** fetch a token and send it on every request:

```sh
curl -u "$CLIENT_ID:$CLIENT_SECRET" https://auth.michael-spisak.com/oidc/token \
  -d grant_type=client_credentials -d audience=hiver -d scope="hiver:jobs hiver:ai"
```

```
Authorization: Bearer <access_token>
```

The token lives 5 minutes. Cache it until 60 seconds before it expires; do not fetch one per request (the SSO allows 60 per 15 minutes). On `401`, fetch a new one and retry once.

Call HiveR from your **backend only**. There is no CORS, and the secret must never reach a browser.

## Conventions

- Base path `/v1`. JSON in and out. Timestamps are RFC 3339. IDs are UUIDs.
- Unknown request fields are rejected. JSON bodies are at most 1 MiB.
- Default rate limit: 10 requests per second per app, burst 20.
- Errors are `application/problem+json`. Branch on `code`, not on `detail`.

```json
{"type":"about:blank","title":"Unprocessable Entity","status":422,"code":"invalid_params","detail":"/sleep: invalid"}
```

| Status | `code` | Meaning |
|---|---|---|
| 401 | `unauthorized` | Token missing, expired, wrong, or the app is unknown or disabled |
| 403 | `missing_scope` | The token lacks `hiver:jobs` or `hiver:ai` |
| 403 | `job_type_not_allowed`, `ai_disabled`, `app_unavailable` | Not allowed for this app |
| 404 | `not_found` | Unknown, or owned by another app |
| 409 | `idempotency_conflict` | Same key, different request |
| 409 | `invalid_state` | For example, canceling a finished job |
| 411 | `length_required` | Upload without `Content-Length` |
| 413 | `payload_too_large` | Body or blob too large |
| 415 | `unsupported_media_type` | Send `Content-Type: application/json` |
| 422 | `invalid_request`, `invalid_params`, `invalid_input`, `unknown_job_type`, `unknown_model` | Fix the request; do not retry |
| 429 | `rate_limited`, `limit_reached`, `ai_concurrency` | Back off |
| 502, 503, 504 | `node_gone`, `node_error`, `no_node_for_model`, `node_timeout` | AI only; retry later |

## Jobs

### Create: `POST /v1/jobs`

Header `Idempotency-Key`: required, 1 to 128 visible ASCII characters.

```json
{"job_type":"echo","params":{"hello":"world"},"priority":5}
```

`priority` is 0 to 9, default 5. Higher runs first.

- `201`: new job. `200`: this key was already used for the same request; you get the existing job.
- Build the key from your own record id (for example `invoice-42-ocr`), so a retry after a timeout cannot create a second job.
- A job can run more than once (crash, lost lease). Your handler and your result processing must tolerate that.
- Defaults per app: 1000 queued jobs, 10000 new jobs per day.

### Job object

```json
{
  "id": "…", "job_type": "echo", "state": "DONE",
  "attempt": 1, "max_attempts": 3,
  "created_at": "2026-12-14T10:00:00Z", "finished_at": "2026-12-14T10:00:02Z",
  "result": {"hello": "world"},
  "output_blobs": [{"id": "…", "name": "text.json", "size": 123, "sha256": "…"}],
  "error": null
}
```

| `state` | Meaning |
|---|---|
| `PENDING` | Waiting for a node |
| `RUNNING` | A node is working on it |
| `RETRYING` | Failed, will run again after a backoff |
| `DONE` | Finished; read `result` |
| `DEAD` | No attempts left; read `error`. An admin can replay it. |
| `CANCELED` | Canceled |

`error` is `{"code","message"}` and is set for `RETRYING`, `DEAD` and `CANCELED`.
The message can contain the end of the handler log, so treat it as untrusted text.

### Other calls

| Call | Result |
|---|---|
| `GET /v1/jobs/{id}` | The job object |
| `GET /v1/jobs?state=&job_type=&limit=&cursor=` | `{"jobs":[…],"next_cursor":…}`. `limit` 1 to 100, default 50. |
| `POST /v1/jobs/{id}/cancel` | `202 {"state":…}`. A running job stays `RUNNING` until the node stops it. |
| `DELETE /v1/jobs/{id}` | `204`. Removes a finished job (`DONE`, `DEAD`, `CANCELED`) with its input and output files at once. `409 not_finished` otherwise: cancel first. |
| `GET /v1/job-types` | The types this app may use, with `params_schema` (JSON Schema) and `timeout_secs` |

Done and canceled jobs are deleted after 30 days, dead jobs after 90. Copy what you need.

## Files (blobs)

1. `POST /v1/blobs` with the raw file as the body and a `Content-Length`. Returns `201 {"id","size","sha256"}`.
2. Put the id in the job parameter the type defines (for `echo`: `blob_id`).
3. Download outputs with `GET /v1/blobs/{id}`; `name` in `output_blobs` says which is which.

Files are encrypted on the server's disk.

| Rule | Value |
|---|---|
| Maximum size | 256 MiB on the server (`HIVER_BLOB_MAX_BYTES`). Cloudflare Tunnel limits a request to 100 MB, and there is no chunked upload. |
| Unused input | Deleted after 24 hours; at most 200 per app |
| Input used by a job | One job only. Kept 7 days (longer while the job is unfinished). |
| Output | Kept 30 days, OCR output 7 days. `DELETE /v1/jobs/{id}` removes files sooner. |

## OCR

Job type `ocr`. Upload the document, then:

```json
{"job_type":"ocr","params":{"blob_id":"<blob id>","languages":["deu","eng"]}}
```

`languages` is optional: `deu`, `eng` or both (default).

| Item | Value |
|---|---|
| Input | PDF, PNG, JPEG or TIFF (multi-page works), at most 100 MB |
| `searchable.pdf` | The document with a text layer |
| `text.json` | `[{"page":1,"text":"…"}]` |
| `result` | `{"pages":2,"chars":1834}` |
| Limits | 30 minutes, 2 GB memory |

- PDF pages that already contain text are not OCRed again; their text is still in `text.json`.
- A signed PDF is processed, but the signature in `searchable.pdf` is no longer valid. Keep your original.
- A password-protected PDF or another file type fails, ending `DEAD` after 2 attempts.
- Fetch the outputs, then call `DELETE /v1/jobs/{id}`.

## Webhooks

HiveR sends a `POST` to your URL (`https` only, public address, no redirects) on `job.done`, `job.dead` and `job.canceled`.

```json
{"event":"job.done","job_id":"…","job_type":"echo","state":"DONE","finished_at":"2026-12-14T10:00:02Z"}
```

The body holds no result. Fetch the job after you verify the request.

| Header | Value |
|---|---|
| `x-hiver-event` | Event name |
| `x-hiver-delivery` | Delivery id; the same on a retry, so use it to drop duplicates |
| `x-hiver-signature` | `t=<unix>,v1=<hex>` |

Verify: `v1 = HMAC-SHA256(secret, "<t>." + raw_body)`, where `secret` is the whole `whsec_…` string.
Compare in constant time. Reject `t` older or newer than 5 minutes.

```js
const crypto = require("node:crypto");

function verify(secret, header, rawBody) {
  const p = Object.fromEntries(header.split(",").map((s) => s.split("=")));
  if (!(Math.abs(Date.now() / 1000 - Number(p.t)) <= 300)) return false;
  const want = crypto.createHmac("sha256", secret).update(`${p.t}.`).update(rawBody).digest();
  const got = Buffer.from(p.v1 ?? "", "hex");
  return got.length === want.length && crypto.timingSafeEqual(got, want);
}
```

Answer `2xx` within 10 seconds. HiveR tries 8 times with growing delays, about 20 minutes in total, then gives up.
**Keep polling as a fallback**, for example for jobs still open after an hour.

## AI (synchronous)

For apps with AI on. The shapes follow the OpenAI API, but only the fields below are accepted.
There is no call that lists models; ask the admin for the names.

`POST /v1/ai/chat/completions`

```json
{"model":"<name>","messages":[{"role":"user","content":"Hi"}],"max_tokens":200,"temperature":0.7,"stream":false}
```

- 1 to 64 messages; roles `system`, `user`, `assistant`; `content` is a string.
- Optional: `max_tokens` (1 to 4096), `temperature` (0 to 2), `top_p` (0 to 1), `n` (only 1), `stop` (up to 4 strings), `stream`.
- `stream: true` returns server-sent events, ending with `data: [DONE]`. A failure mid-stream is `event: error`.

`POST /v1/ai/embeddings`

```json
{"model":"<name>","input":["first text","second text"]}
```

1 to 64 strings, 32 KiB each. The model sets a tighter limit: `bge-m3` takes 8192 tokens per string and returns 1024 numbers. Split longer text (about 15,000 characters per piece is safe).
Store the model name next to each vector: vectors from different models cannot be compared.

Limits: 256 KiB body, 4 requests in flight per app, 60 seconds of silence before a timeout.
There is **no fallback to the queue**: on `503 no_node_for_model` wait (`Retry-After`) and try again.
Nodes can be off by schedule, so every AI feature must cope with that.

## Example

```sh
TOKEN=$(curl -s -u "$CLIENT_ID:$CLIENT_SECRET" https://auth.michael-spisak.com/oidc/token \
  -d grant_type=client_credentials -d audience=hiver -d scope=hiver:jobs | jq -r .access_token)

curl -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" -H "Idempotency-Key: demo-1" \
  -d '{"job_type":"echo","params":{"hello":"world"}}' https://hiver.example.com/v1/jobs

curl -H "Authorization: Bearer $TOKEN" https://hiver.example.com/v1/jobs/<id>
```

## Add a job type

Apps cannot do this themselves. It is a change in the HiveR repo:

1. Add a `JobTypeDef` in `crates/core/src/job/types.rs`: name, parameter schema, result schema, blob parameter names, default limits.
2. Write the handler image in `handlers/<name>/`.
3. Release the server, then set the image by digest: `PATCH /v1/admin/job-types/<name>` with `{"image":"name@sha256:…"}`.
4. Allow the type for the app: `hiverctl app allow <app id> <types…>`.

The handler contract:

| Item | Rule |
|---|---|
| Input | `/in/params.json`; each input blob is `/in/<blob id>` (read only) |
| Output | `/out/result.json`, required, a JSON object of at most 1 MiB |
| Output files | Up to 8 other regular files in `/out` become `output_blobs`; the file name (letters, digits, `. _ -`) is kept |
| Scratch space | `/tmp`, in memory: half the memory limit, at least 256 MB |
| Success | Exit code 0. Any other code, a timeout or out of memory is a failed attempt. |
| Sandbox | No network, read-only root file system, user 65534, no capabilities, 256 processes |

Tell us for each new type: the parameters, the result, file sizes, run time, memory, and whether it needs a GPU or the network.
The sandbox has **no network**, so a job cannot call other services.

## Not for apps

`/v1/agent/*` is the agent protocol. `/v1/admin/*` is for admins (`hiverctl`).
`/healthz` answers `ok`, without sign-in.
