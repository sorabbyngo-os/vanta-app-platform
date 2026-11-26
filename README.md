# Vanta Application Platform

A Rust application platform for the Sorabbyngo OS ecosystem.

## Current capabilities

- Discover installed applications through XDG application directories.
- Parse desktop-entry metadata and visibility rules.
- Resolve application executables.
- Prepare application launch plans.
- Support D-Bus application activation.
- Spawn and supervise application processes.
- Provide a command-line catalog inspection utility.

## Workspace

The workspace currently contains one library crate:

- `vanta-app-platform` — application catalog, resolution, launch, D-Bus activation, and process management.

## Development

Run the test suite:

```bash
cargo test --workspace
Check formatting:
cargo fmt --all -- --check


Run Clippy:
cargo clippy --workspace --all-targets


Inspect the discovered application catalog:
cargo run -p vanta-app-platform --bin catalog-audit


Architecture
The platform is designed to remain independent of any particular desktop shell or compositor. Shells should integrate through platform APIs and their own event-loop adapters rather than making the platform depend on shell-specific frameworks.
Project status
Early development. Public APIs and behavior may evolve as the platform is separated from the Vanta desktop shell.
