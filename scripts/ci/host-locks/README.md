# Exact CI host locks

Each lockfile belongs to the standalone manifest written by the OpenCode 2 or
Oh My Pi installer in `scripts/ci`. The installer copies it to `bun.lock` in
the temporary host project and installs with `--frozen-lockfile`. This keeps
the registry attempt and the cache retry on the same dependency graph.

When changing a host pin, write the manifest from the corresponding installer
to a fresh directory, run `bun install --lockfile-only --ignore-scripts` with
the CI Bun version and the same linker flag as the installer, and copy the
result here as `oc2-<version>.lock` or `omp-<version>.lock`.
