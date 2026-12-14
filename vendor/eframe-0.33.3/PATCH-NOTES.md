---
lang: en-GB
---

# Hidden-window scheduling backport

This is the crates.io eframe 0.33.3 source with the final reviewed native
hidden/minimised-window changes from upstream pull request 7905 applied.
It retains the existing application API and dependency versions.

The change processes pending viewport commands for windows that do not receive
redraw events, avoids polling them continuously, throttles their already
requested repaints and includes them in the backend's existing sleep guard.
It does not create repaint work for an otherwise idle hidden window.

Original package, source and modified-file fingerprints are recorded in the
adjacent provenance record. The original Apache and MIT licences are retained.
The shared Cargo registry cache is unchanged.

Upstream fix: <https://github.com/emilk/egui/pull/7905>

First upstream release containing the fix: eframe 0.34.0.
