# include

## Overview
Public C include root of the engine. `build.rs` passes this directory as the include path when compiling `src/c` and exports it to dependents as `DEP_APPINE_ENGINE_INCLUDE` [../build.rs:main]. Headers are namespaced under `appine/`, so consumers write `#include "appine/engine.h"` [../src/c/internal.h:#include].

## Subdirectories & Boundaries
- appine: [./appine/README.md](./appine/README.md) - `engine.h`, the engine's only public C header: CPU state layout, exit reasons, soft-MMU, fault guard and Tier 1 DBT entry points.
