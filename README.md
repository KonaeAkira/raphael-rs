# Raphael XIV

[<img src="https://img.shields.io/discord/1244140502643904522?label=Discord&logo=discord&logoColor=white"/>](https://discord.com/invite/m2aCy3y8he)
[<img src="https://img.shields.io/github/downloads/KonaeAkira/raphael-rs/total?label=Downloads&color=%23dedede"/>](https://github.com/KonaeAkira/raphael-rs/releases)

:link: [www.raphael-xiv.com](https://www.raphael-xiv.com/) (stable release)

:link: [preview.raphael-rs.pages.dev](https://preview.raphael-rs.pages.dev/) (dev preview)

Raphael is a crafting rotation solver for the online game Final Fantasy XIV.
It produces crafting macros that are tailored to your stats.

## Contents <!-- omit in toc -->

- [Optimal macro selection](#optimal-macro-selection)
- [How does it work?](#how-does-it-work)
- [Running the native version](#running-the-native-version)
- [Building from source](#building-from-source)
  - [Experimental Tropical solver](#experimental-tropical-solver)
  - [Native GUI](#native-gui)
  - [Web GUI](#web-gui)
  - [Native CLI](#native-cli)
- [Contributing](#contributing)

## Optimal macro selection

The following is the specification of how the optimal macro is selected:

- The generated macro must be able to finish the synthesis, i.e. reach 100% progress.
- Valid macros are then ranked based on these criteria, in order:
  - Quality reached, capped at the target quality defined in the solver configuration. (Higher is better)
  - Number of macro steps. (Lower is better)
  - Total macro duration, in seconds. (Lower is better)

Anything not mentioned in the above specification is not guaranteed to be taken into account.
If you would like to change/amend the specification, please submit a feature request.

If you find a macro that beats the generated macro according to the specification above, please submit a bug report.

## How does it work?

- Short answer: Branch-and-bound, best-first-search, dynamic programming, Pareto optimization.
- Long answer: [Algorithm Overview](https://github.com/KonaeAkira/raphael-rs/wiki/Algorithm-Overview)

## Running the native version

The solver's native version can be downloaded as a prebuilt application from the
[Releases](https://github.com/KonaeAkira/raphael-rs/releases) page, or alternatively via the
[Nix](https://nixos.org) package manager. The latter also bundles [the CLI](#native-cli) in the package.

### Running the native GUI in an ephemeral shell
```bash
nix-shell -p raphael-xiv --run raphael-gui
```

### Installing the solver on your machine
Non-NixOS
```bash
nix-env -iA nixos.raphael-xiv
```

NixOS (in `configuration.nix`)
```nix
  environment.systemPackages = [
    [...]
    pkgs.raphael-xiv
  ];
```

## Building from source

The [Rust](https://www.rust-lang.org/) toolchain is required to build the solver.
The current minimal supported Rust version (MSRV) is 1.92.0.

### Experimental Tropical solver

The default solver is the existing best-first search (`MacroSolver`).
[`TropicalSolver`](raphael-solver/src/tropical/mod.rs) is compiled alongside it.
Select it under **Solver settings** in the GUI, or with `--solver` in the CLI:

```sh
cargo run --release -p raphael-cli -- solve --recipe-id 1945 --level 5 --stats 39 39 194 --solver tropical
```

The stock solver never runs when Tropical is selected. If Tropical cannot solve
a craft, it returns an error. The GUI only reuses saved rotations from the
selected solver.

Tropical has no memory limit. It can use tens of gigabytes when specialist
actions are combined with Stellar Steady Hand charges.

[Horizon](raphael-solver/src/tropical/horizon/mod.rs) tries successively
longer macros that reach the target quality. It can also rule out a finish
using a progress bound. Unresolved requests go to
[Contour](raphael-solver/src/tropical/contour/mod.rs), which searches across
all lengths and can optimize partial quality. It starts at the original
crafting state with no incumbent.
If the first search requested a quality bound, the second reuses the
[table built for this query](raphael-solver/src/tropical/query.rs). Failed
lengths and search frontiers are discarded.

Both searches use the same [max-plus update](raphael-solver/src/tropical/algebra.rs)
in their bounds. In `best + child * edge`, multiplication adds the edge's
value to the child's score and addition keeps the better alternative.
[Horizon](raphael-solver/src/tropical/horizon/bound.rs) prices CP, durability
and turns available for repairs. [Contour](raphael-solver/src/tropical/contour/bound.rs)
prices elapsed ticks for progress and uses saturating addition for packed
quality scores. Each search keeps its own vectorized loop.

The CLI example above reaches 96 of 120 quality in four lines. Set
`RUST_LOG=info` to see the `Tropical / Horizon` and `Tropical / Contour` timers.
Either search can request the shared bound, so `Tropical / Pooled Bound`
runs at most once per solve.

The Tropical solver requires normal conditions, level 1–100, base progress
and quality gains of 1–2,000, at most 2,000 CP and durability in multiples
of five from 5 to 100. Required progress must be positive. The remaining
quality target after initial quality must be 1–65,534. Positive Stellar
Steady Hand charges require the action to be available. Unsupported settings
return an error. Use the stock solver for those settings, including
**Ensure 100% reliability** and an already satisfied quality target.

For a native release build with checked arithmetic, debug assertions and
panic unwinding, set the following Cargo overrides for that invocation.

```sh
CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS=true \
CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=true \
CARGO_PROFILE_RELEASE_PANIC=unwind \
cargo build --release -p raphael-cli
```

### Native GUI

The GUI is built with [Dioxus](https://dioxuslabs.com). To build and run the application:

```
cargo run --release --package raphael-gui
```

On Linux, the native GUI needs WebKitGTK and libxdo:

- Arch: `pacman -S webkit2gtk-4.1 xdotool`
- Debian/Ubuntu: `apt install libwebkit2gtk-4.1-dev libgtk-3-dev libxdo-dev`

### Web GUI

The web version is built with [Trunk](https://trunkrs.dev) and needs a nightly toolchain (pinned in `rust-toolchain.toml`) for the multi-threaded solver:

```
./raphael-gui/serve-web.sh   # dev server on http://localhost:8080
./raphael-gui/build-web.sh   # production build into distrib/
```

See [raphael-gui/README.md](raphael-gui/README.md) for details.

### Native CLI

To build and run the command-line interface (CLI):

```
cargo run --release --package raphael-cli -- <cli-args>
```

The CLI currently supports searching for items and solving for crafting rotations. Run the following to see the relevant help messages:

```
cargo run --release --package raphael-cli -- --help
cargo run --release --package raphael-cli -- search --help
cargo run --release --package raphael-cli -- solve --help
```

Some basic examples:

```
cargo run --release --package raphael-cli -- search --pattern "Fiberboard"
cargo run --release --package raphael-cli -- solve --recipe-id 36183 --stats 5400 4900 600
```

The CLI can also be installed so that it can be called from anywhere:

```
cargo install --path raphael-cli
```

## Contributing

First of all, thank you for your interest in contributing to the project!

If you are looking for things to help out on, the [Open Issues](https://github.com/KonaeAkira/raphael-rs/issues) are a good place to start.

If you already have something in mind, feel free to open a pull request.
Although ideally, you would discuss your idea on [Discord](https://discord.com/invite/m2aCy3y8he) beforehand to make sure it fits the general direction of the project and that no one else is already working on it.

Before submitting a pull request, make sure all tests are ok by running:

```
cargo test --workspace
```

> [!IMPORTANT]
> Pull requests should be opened against the `preview` branch. The `main` branch is for releasing.
