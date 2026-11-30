# Contributing to PokéAgent

Thanks for your interest — issues and pull requests are very welcome.

## Ways to help

- **Bug reports** — open an issue with steps to reproduce, your OS, and your Bun and Rust versions (`bun --version`, `cargo --version`).
- **Feature ideas** — open an issue and describe the use case; small proposals are easier to merge than big ones.
- **Pull requests** — fixes, new building sprites, extra trainer classes, platform polish.
- **Art & themes** — compatible pixel-art tilesets / sprite packs (CC0 or similarly permissive) are especially welcome.

## Development setup

```bash
git clone https://github.com/sambeevors/PokeAgent.git
cd PokeAgent
bun install
bun start
```

Open <http://localhost:4445>. See the [README](README.md) for the full architecture overview and env vars.

## Before opening a PR

- Keep TypeScript strict — no `any`. Keep Rust clean under `cargo clippy --workspace --all-targets`.
- Code and identifiers in English.
- Commit messages follow conventional style: `feat:`, `fix:`, `refactor:`, `docs:`, etc.
- Run `cargo test` if you touched server code, and `cd client && bun test` if you touched the client.
- If you change UI, include a screenshot or short clip in the PR description.

## Licensing

By contributing, you agree that your contributions will be licensed under the [MIT License](LICENSE) that covers the project.
