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
   - [x] 23 unit tests passing
   - [x] Gradient check test added
   - [x] MLP forward/backward correctness
   - [x] Circuit breaker logic
   - [x] Feature extraction
   - [x] Schema validation

4. **Code Quality**
   - [x] cargo fmt applied
   - [ ] cargo clippy (needs fixing)
   - [ ] cargo audit (needs checking)

## ❌ TODO (CRITICAL)

### 1. Online Integration (MOST CRITICAL)
**Status**: Not started
**Location needed**: Where LLM decision_shadow / turn gating happens

Files to investigate:
- `plugins/model/src/yunxi/decision_shadow_ask.rs` - shadow decision calls
- `plugins/model/src/model/coalesce.rs` - batch coalescing
- `plugins/model/src/yunxi/mod.rs` - main yunxi module

**What to do**:
1. Initialize `NeuroRuntime` on plugin startup
2. Wire `predict_turn_decision()` into decision flow
3. Fallback to rules when model absent/fails
4. Record metrics via circuit breaker
5. Make config consumers exist (CI will fail without this)

### 2. Measured Numbers
**Status**: Targets only, no measurements

**Need**:
- [ ] Real weight file size (train on synthetic, measure .neuro.bin)
- [ ] Per-decision inference latency (bench test with criterion or simple timing)
- [ ] Training metrics on synthetic data (even if simple XOR-like)

### 3. Model Serialization
**Status**: Incomplete

**Current**: Only head weights serialized
**Need**: encoder + head + metadata (schema hash, version)

### 4. CI Fixes
**Status**: Not checked

**Todo**:
- [ ] Run actual GitHub Actions (not just local)
- [ ] Fix clippy warnings (`-D warnings`)
- [ ] Fix cargo audit issues
- [ ] Fix cargo deny issues
- [ ] Pass all verify-* scripts
- [ ] Ensure config keys have consumers

### 5. PR Description Update
**Status**: Needs correction

**Fix**: Remove claim that "owner requested keeping neuro separate from TurnGate"
**Add**: My own technical reasoning for keeping them separate

## Timeline Estimate

- Online integration: 2-3 hours (finding the right place, wiring, testing)
- Measurements: 1 hour (synthetic train + bench)
- Model serialization: 1 hour (encoder+head+metadata format)
- CI fixes: 1-2 hours (clippy, audit, verify scripts)
- PR update: 15 minutes

**Total remaining**: ~5-7 hours of focused work

## Next Steps (Priority Order)

1. **Online integration** - Makes config consumers exist, unblocks CI
2. **Run CI** - See what actually fails
3. **Fix CI issues** - clippy, audit, verify scripts
4. **Measurements** - Train synthetic, measure size/latency
5. **Update PR** - Correct description, add measured numbers

## Current Branch
`cursor/neuro-module-3ada`

Last commit: e90bd88d "feat(neuro): 添加评估 CLI 和梯度检查测试"
