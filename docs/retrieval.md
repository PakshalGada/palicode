# Retrieval and semantic index

palicode can retrieve relevant code with local embeddings plus keyword search.
The semantic index is **opt-in** and **local by default**.

## Privacy

- Embeddings are sent to `[semantic] base_url`, which defaults to a local Ollama
  endpoint (`http://127.0.0.1:11434`).
- A non-local endpoint is refused unless `allow_remote = true` is set explicitly.
- The index is stored at `.palicode/cache/semantic.db` inside the project.
- Files are discovered with the same ignore rules as the repo map (`.gitignore`,
  global git excludes), and `target/`, `node_modules/`, `dist/`, and `.git/` are
  skipped.
- No index content leaves the machine except the chunk text sent to the configured
  embedding endpoint.

## Enable and build

```toml
[semantic]
enabled = true
provider = "ollama"
model = "nomic-embed-text"
base_url = "http://127.0.0.1:11434"
allow_remote = false
max_files = 10000
max_chunks = 20000
chunk_lines = 80
```

```bash
palicode semantic index          # incremental: unchanged files are skipped
palicode semantic status
palicode semantic search "where is authentication checked"
```

Chunks come from repo-map symbol ranges when available, otherwise fixed line
windows. Each chunk is content-hashed, so editing one function re-embeds only the
affected chunks. The TUI also refreshes the index in the background at startup
when `enabled = true`.

## Hybrid retrieval

```toml
[retrieval]
enabled = true
auto = false        # inject a retrieval section at the start of small-model turns
top_k = 8
budget_tokens = 1200
```

`palicode semantic search` and the `retrieve` tool merge vector neighbors with
keyword hits, dedupe overlapping results, and return file:line snippets within
the token budget. With `auto = true`, Core/Local turns receive a small
`<retrieved_context>` section before the model runs.

## Search kinds

```bash
palicode search --kind session "needle"   # FTS5 session history
palicode search --kind symbol AgentSession
palicode search --kind code "verify_signature"
palicode search --kind all "retrieval"
```

`--kind code` uses the bounded keyword scanner; `--kind symbol` reads the
repo-map cache.
