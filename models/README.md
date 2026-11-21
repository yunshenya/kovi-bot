# Intrinsic model assets

The large intrinsic model weights are intentionally not tracked in the source
repository. The Rust MiniMind/SigLIP inference implementation has been retired;
QQ uses the external model endpoint configured under `[server_config]`. These assets and
the downloader are retained for reproducing the historical experiments described
in `docs/local-brain-runbook.md`, rather than for running the bot.

To reproduce an experiment, download a complete, verified bundle with:

```bash
./scripts/download-model.sh --variant text
```

Use `--variant full` to include the vision assets for an experiment. Both variants
are installed under `models/yunxi-intrinsic/minimind-3o` by default; use `--dest`
to select another directory.

The bundle manifests and third-party notices live in `model-assets/`; the
runtime directory remains ignored so a source checkout does not accidentally
carry hundreds of megabytes of weights.
