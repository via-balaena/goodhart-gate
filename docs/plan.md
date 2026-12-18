# Plan

Work planned for the gate that is neither a rule nor an open question of `SPEC.md`.

The entry below was written in Brightfield's `docs/plan-spec-fixes.md` (github.com/via-balaena/brightfield), under "Before L3: `goodhart-gate`", and moved here unchanged (owner, 2026-12-17). In it, "the code" is Brightfield's pull request #10 and L3 is a layer of Brightfield's plan.

- **Its first end-to-end test, after the code** (owner, 2026-12-11): CLM's own fine-tuning loop (github.com/Contrastive-LM/CLM, `docs/FINETUNING.md`), run through the gate, with `evaluation/bon_eval.py` as the scorer. CLM's encoder is Qwen3-8B, whose weights alone are about 16 GB at bf16, so the test needs a cloud GPU or a quantized encoder; whether CLM runs with one isn't checked. Whether the test produces useful cases is unknown. L3 doesn't wait for it; that was chosen with the code, not by the owner.
