Templates for `tests/composition.rs`, which copies them out of this repository
and fills in the `@...@` words. `plugin/` becomes two plugin projects, one used
by path and one from a git repository; `deployment/` combines them with the
core, as an operator would (ADR 0012 section 9). A line that ends in
`plugin-b` is dropped to build the deployment without that plugin.
