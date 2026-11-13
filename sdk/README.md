# palicode SDKs

`palicode serve` exposes a local HTTP + SSE API. Start it with:

```bash
palicode serve --port 8787
```

The bearer token is printed on startup. All `/v1` routes require it; `/health`
does not.

## Rust

The crate ships a client:

```rust
let client = palicode::sdk::Client::new("http://127.0.0.1:8787", token);
let session = client.create_session().await?;
let turn = client.send(&session.session_id, "run the tests").await?;
println!("{}", turn.result);
```

## TypeScript

```ts
import { PalicodeClient } from "./sdk/typescript/palicode";
const client = new PalicodeClient("http://127.0.0.1:8787", token);
const session = await client.createSession();
const turn = await client.send(session.session_id, "run the tests");
```

## Python

```python
from sdk.python.palicode import PalicodeClient
client = PalicodeClient("http://127.0.0.1:8787", token)
session = client.create_session()
turn = client.send(session["session_id"], "run the tests")
```

## Events

`GET /v1/sessions/<id>/events` is an SSE stream of agent events:
`turn_started`, `text_delta`, `reasoning_delta`, `tool_call`, `tool_result`,
`usage`, `response_stats`, `status`, `diff`, and `turn_finished`.
