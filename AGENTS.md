# Barness
A custom AI agent harness in Rust, for coding and security research.

## Code style
IMPORTANT: Avoid code comments like the plague. 
This includes doc comments, section headers, TODOs, explanatory notes, and commented-out code.
- Express meaning through names, types, and tests.
- If code would need explaining prefer to restructure it until it does not.
- Functional lines such as `#!/usr/bin/env bash` and Rust attributes are not comments.
- If a comment seems like the only alternative to explain truly strange and unavoidable patterns then a minimal comment could be tolerated.

## Layout
- `crates/barness-core`: agent loop, subagents, model client, tools, sandbox, and SQLite session store. It knows nothing about sockets or interfaces. Only the server uses it, through `Harness`, which finds, starts, and resumes sessions in one project, and `Conversation`, which is one running agent.
- `crates/barness-server`: keeps the open sessions running and lets interfaces join and leave them over a Unix socket, one JSON object per line. `serve` runs the server. `Client` connects to it and starts it when needed.
- `crates/barness-cli`: the `barness` command, which is the interface and also contains the server as `barness serve`. Interfaces use only `Client` and the types that `barness-server` exports.
- `~/.config/barness/`: `config.toml` is the only configuration, defined in `config.rs`, `AGENTS.md` holds the user's instructions for every project, and `skills/` holds skills for Barness only. Skills also come from `.agents/skills` in the project and in the home folder. Nothing specific to one language or toolchain belongs in the code.
- `scripts/vllm.sh`: starts and stops the local test model.

## Server
- It runs as the systemd user unit `barness`. Use `journalctl --user --unit barness` for its output and `systemctl --user stop barness` to stop it. Close open interfaces first, since they start it again.
- After a rebuild, the next `barness` replaces an older server once no agent is working and no background command is running.
- It must never listen on a network port. Agents share the network, so a port would let them out of their sandbox.

## Model independence
The local model is a small stand-in for testing. Never base a design decision, limit, prompt, or feature on what it can or cannot do. Design for capable models, and read model properties such as the context window from the server.

## Scope
Keep changes small and get things working before adding features. Do not build ahead of the current step.

This is an early prototype. Never write database migrations or other backward compatibility code. When the SQL schema changes, edit `schema.sql`, increase `SCHEMA_VERSION`, and delete the database.

## Checks
Run all three in every iteration, after each code change and before reporting work as done:
```bash
cargo fmt
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

- Fix failures before moving on. Do not silence lints or weaken tests to get a pass.
- Add a test when breaking the behavior would lose data, escape the sandbox, stall or mislead the agent, or go unnoticed in use. Do not test libraries, constants, decoration, or exact wording.
- Test each behavior once. Look for a test to extend or a table to add a row to before writing a new one.
- Check once that a new test fails when its code is broken.
- If a check fails or was skipped, say so.

With the local model running:
```bash
cargo test -p barness-core live:: -- --ignored --test-threads=1
```

## Local model
`scripts/vllm.sh start|stop|status|logs`

The server runs on the user's desktop machine. Do not remove or raise its memory, CPU, or GPU limits without asking.
