# Intrinsic model metadata

This directory preserves the small, tracked metadata for historical
MiniMind-3o experiments. The actual weight files stay outside the Git repository
under `models/yunxi-intrinsic/`. The current bot uses the external model API
configured by `[server_config]`; it does not load these bundles.

Each historical variant has a complete asset manifest:

- `yunxi-intrinsic/minimind-3o-text/manifest.toml` enables text inference only.
- `yunxi-intrinsic/minimind-3o-full/manifest.toml` includes the vision assets.

Keep the manifests and the downloaded bundle in sync when publishing a mirror
or GitHub Release asset. The download script verifies the same hashes recorded
here before it atomically installs the selected bundle.
