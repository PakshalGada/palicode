# Formatters

Formatters are opt-in:

```toml
[tools.formatters]
enabled = true
```

With no custom rules, palicode uses built-in presets after successful edits:

| Files | Formatter |
|---|---|
| `.rs` | `rustfmt --edition 2024` |
| `.go` | `gofmt -w` |
| `.py` | `ruff format`, then `black` |
| JS/TS/JSON/CSS/MD/YAML/HTML | project `prettier`, then `biome` |
| `.sh`, `.bash` | `shfmt -w` |
| C/C++ | `clang-format -i` |
| Kotlin | `ktlint -F` |
| Terraform | `terraform fmt` |
| Elixir | `mix format` |
| Dart | `dart format` |
| Lua | `stylua` |

The first successful formatter wins. Failures are reported in the tool result
but never fail the edit. Custom rules still take precedence:

```toml
[[tools.formatters.rules]]
extensions = ["rs"]
command = "rustfmt --edition 2024 {file}"
```
