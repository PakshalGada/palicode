# Language servers

Enable built-in presets:

```toml
[lsp]
enabled = true
```

When a file extension matches, palicode starts:

| Language | Command |
|---|---|
| Rust | `rust-analyzer` |
| Python | `pyright-langserver --stdio` |
| TypeScript/JavaScript | `typescript-language-server --stdio` |
| Go | `gopls` |
| C/C++ | `clangd` |
| Java | `jdtls` |
| Ruby | `ruby-lsp` |
| PHP | `intelephense --stdio` |
| Lua | `lua-language-server` |
| Bash | `bash-language-server start` |
| YAML | `yaml-language-server --stdio` |
| JSON | `vscode-json-language-server --stdio` |

The binary must already be installed; palicode does not download it. Root
markers (for example `Cargo.toml`, `pyproject.toml`, `tsconfig.json`, `go.mod`)
select the workspace root. Explicit `[lsp.servers.<name>]` entries always win.

The LSP tools expose diagnostics, definition, references, document/workspace
symbols, and rename.
