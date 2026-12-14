# AI fit estimate: accuracy

Status: **not measured yet.** No `llama-server` build or real model was available when Step 7 was built. The "done when" item (estimate vs measured RSS for 2 real models, with an error margin) is open.

## What the estimate says
`crates/core/src/fit.rs`. All sizes in MiB, every part rounded up.

    ram_needed = (file size − GPU layers × file size / n_layers) + kv_bytes_per_token × ctx + compute_buffer + 1024 margin

The server shows it as "estimate", never as a promise (`GET /v1/admin/models/{id}/fit`, `hiverctl model fit`).

Its inputs per model (`n_layers`, `kv_bytes_per_token`, `compute_buffer_mb`) are typed in by the admin. Wrong inputs give a wrong estimate. Take them from the GGUF metadata (`llama-server` prints them at load).

## How to measure (about 30 minutes per model)
1. Add the model: `hiverctl model add …`. Put it on a node with `hiverctl placement add`. Note the estimate (`ram_needed_mb`, without the 1024 margin: subtract it).
2. Wait until the placement shows `loaded`. Send one chat request of about `ctx` tokens so the KV cache is touched.
3. On the node, read the RSS of the `llama-server` child: `ps -o rss= -p $(pgrep -f "llama-server.*<model file>")` (KiB; divide by 1024).
4. Fill the table. Error = (estimate without margin − measured) / measured.

| Model | Quant | ctx | GPU layers | Estimate (no margin) MiB | Measured RSS MiB | Error |
|---|---|---|---|---|---|---|
| _not measured_ | | | | | | |
| _not measured_ | | | | | | |

Rule of use until measured: the 1024 MiB margin is the only safety. Do not place a model whose verdict leaves under about 1 GiB spare on a node that also runs jobs.
