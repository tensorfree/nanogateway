# Examples

Runnable `nanogateway` configurations. Point the gateway at one with
`--config`:

```sh
nanogateway --config crates/examples/custom-provider/config.toml
```

| Example | What it shows |
| --- | --- |
| [`custom-provider`](./custom-provider/config.toml) | A user-defined, OpenAI-compatible provider (`localhost:5000`) wired up with the OpenAI special routes. |

Each example's config file carries header comments explaining what it does and
how to call it. Several are exercised by the end-to-end test suite (see
`crates/nanogateway/tests/e2e/examples.rs`) so they stay working.
