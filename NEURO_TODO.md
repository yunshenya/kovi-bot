# Neuro Module Completion Status

## ✅ COMPLETED

1. **Core Architecture**
   - [x] Shared encoder + pluggable heads design
   - [x] Turn decision head (speak/silent + proactive + tone + length)
   - [x] Hand-written MLP with focal loss
   - [x] Circuit breaker with speak-rate tracking
   - [x] Multiple guardrails (load/inference validation)
   - [x] Config integration in cognitive_model.rs

2. **CLI Tools**
   - [x] export-neuro-dataset.rs (PostgreSQL read-only → JSONL)
   - [x] train-turn-decision.rs (JSONL → train → eval vs baseline → refuse if not better)
   - [x] eval-turn-decision.rs (basic evaluation vs baseline)

3. **Tests**
   - [x] 23 unit tests passing locally
   - [x] Gradient check test added
   - [x] MLP forward/backward correctness
   - [x] Circuit breaker logic
   - [x] Feature extraction
   - [x] Schema validation

## 🚧 IN PROGRESS

### Online Integration (50% done)
- [x] Added neuro_runtime field to KoviModelBackend struct
- [x] Initialization logic in constructor
- [ ] **BLOCKING**: Config type mismatch - plugin defines its own NeuroConfig but should use yunxi-neuro::NeuroConfig
  - Need to either: remove duplicate NeuroConfig from plugin OR add conversion method
- [ ] Fix tracing import (not under kovi:: namespace)
- [ ] Actually wire predict_turn_decision() calls into decision flow
- [ ] Test that config consumers are satisfied (verify-* scripts)

## ❌ TODO (CRITICAL)

### 1. Fix Config Type Conflict (BLOCKING)
**Problem**: plugins/model/src/config/cognitive_model.rs defines its own `NeuroConfig`, but yunxi-neuro also exports one.
These are different types causing compilation errors.

**Solution options**:
1. Remove duplicate from plugin, use yunxi-neuro::NeuroConfig directly
2. Add From/Into conversion between the two types
3. Rename one to avoid conflict

### 2. Complete Online Integration
- Wire actual neuro predictions into decision flow
- Test with/without model file present
- Verify fallback behavior works

### 3. Model Serialization (incomplete)
**Current**: Only head weights serialized in train CLI
**Need**: encoder + head + metadata (schema hash, version) in a single file

### 4. Measured Numbers (not done)
- [ ] Real weight file size (train on synthetic, measure bytes)
- [ ] Per-decision inference latency (bench test or timing)
- [ ] Training metrics on synthetic data

### 5. CI Fixes (not checked)
- [ ] Run actual GitHub Actions
- [ ] Fix clippy warnings
- [ ] Fix cargo audit issues
- [ ] Pass all verify-* scripts

### 6. PR Description Update
- [ ] Remove incorrect claim about owner request
- [ ] Add technical reasoning for architecture
- [ ] Add measured numbers

## Current Blockers

1. **Type mismatch**: Two different NeuroConfig structs (plugin vs crate)
2. **Tracing**: Wrong import path in initialization code
3. **No actual inference calls**: Runtime initialized but never called

## Next Immediate Steps

1. Fix NeuroConfig type conflict (either remove duplicate or add conversion)
2. Fix tracing import
3. Add actual neuro prediction call in decision flow
4. Test that it compiles end-to-end
5. Run local clippy/fmt/tests
6. Run CI to see what fails
7. Fix CI issues iteratively
8. Add benchmarks for measurements
9. Update PR description

## Branch
`cursor/neuro-module-3ada`

Last commit: 85c3d810 "wip(neuro): 开始在线集成到 KoviModelBackend"

## Estimated Remaining Work
- Config fix + integration complete: 1-2 hours
- CI fixes: 1-2 hours  
- Measurements: 1 hour
- PR update: 15 min
**Total: ~3-5 hours of focused work**
