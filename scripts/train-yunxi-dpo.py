#!/usr/bin/env python3
"""
芸汐权重级 LoRA + DPO 微调脚本（彻底零提示词工程，把真实表达习惯直接训练进开源模型权重）。

用法示例：
  1. 仅拉取并预览云端沉淀的 DPO 三元组（无需 GPU）：
     JARVIS_TOKEN=... python3 scripts/train-yunxi-dpo.py --base-url https://kovi.yunshen.life --dry-run

  2. 在有 GPU 的机器上给任意开源小模型（如 Qwen2.5-3B-Instruct / Qwen2.5-7B-Instruct）跑 LoRA DPO 微调：
     pip install torch transformers peft trl datasets accelerate
     JARVIS_TOKEN=... python3 scripts/train-yunxi-dpo.py \
       --base-url https://kovi.yunshen.life \
       --model Qwen/Qwen2.5-3B-Instruct \
       --output ./out/yunxi-lora-dpo
"""

import argparse
import json
import os
import sys
import urllib.request
from pathlib import Path


def fetch_dpo_jsonl(base_url: str, token: str, out_path: Path) -> list[dict]:
    url = base_url.rstrip("/") + "/api/jarvis/neural/export-dpo.jsonl"
    req = urllib.request.Request(url, headers={"Authorization": f"Bearer {token}"})
    with urllib.request.urlopen(req, timeout=20) as resp:
        raw = resp.read().decode("utf-8")
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(raw, encoding="utf-8")
    rows = [json.loads(line) for line in raw.splitlines() if line.strip()]
    return rows


def main() -> int:
    parser = argparse.ArgumentParser(description="Train Yunxi LoRA+DPO adapter from live Jarvis DPO pairs")
    parser.add_argument("--base-url", default="https://kovi.yunshen.life", help="Jarvis 服务地址")
    parser.add_argument("--token", default=os.environ.get("JARVIS_TOKEN", ""), help="Jarvis Bearer Token")
    parser.add_argument("--dataset", default="./runtime/yunxi-dpo.jsonl", help="本地缓存的 DPO JSONL 路径")
    parser.add_argument("--model", default="Qwen/Qwen2.5-3B-Instruct", help="开源基座模型 ID 或本地路径")
    parser.add_argument("--output", default="./runtime/yunxi-lora-dpo", help="微调 LoRA 输出目录")
    parser.add_argument("--epochs", type=int, default=3)
    parser.add_argument("--lr", type=float, default=5e-5)
    parser.add_argument("--dry-run", action="store_true", help="仅拉取并校验 DPO 数据集，不启动训练")
    args = parser.parse_args()

    dataset_path = Path(args.dataset)
    if args.token:
        rows = fetch_dpo_jsonl(args.base_url, args.token, dataset_path)
        print(f"[yunxi-dpo] 已从 {args.base_url} 拉取 {len(rows)} 条标准 DPO 三元组 -> {dataset_path}")
    elif dataset_path.exists():
        rows = [json.loads(l) for l in dataset_path.read_text(encoding="utf-8").splitlines() if l.strip()]
        print(f"[yunxi-dpo] 已读取本地数据集 {len(rows)} 条 -> {dataset_path}")
    else:
        print("错误：请通过 --token 或环境变量 JARVIS_TOKEN 提供访问令牌，或提供本地 --dataset JSONL 文件。", file=sys.stderr)
        return 1

    if rows:
        sample = rows[-1]
        print("[yunxi-dpo] 最新样本预览:")
        print("  prompt  :", sample.get("prompt"))
        print("  chosen  :", sample.get("chosen"))
        print("  rejected:", sample.get("rejected"))

    if args.dry_run:
        return 0

    if len(rows) < 4:
        print(f"[yunxi-dpo] 当前仅有 {len(rows)} 条 DPO 三元组，建议至少积累 20+ 条后再启动 LoRA 微调。", file=sys.stderr)
        return 2

    from datasets import Dataset
    from peft import LoraConfig
    from transformers import AutoModelForCausalLM, AutoTokenizer
    from trl import DPOConfig, DPOTrainer

    ds = Dataset.from_list([
        {"prompt": r["prompt"], "chosen": r["chosen"], "rejected": r["rejected"]}
        for r in rows
    ])
    tokenizer = AutoTokenizer.from_pretrained(args.model, trust_remote_code=True)
    if tokenizer.pad_token is None:
        tokenizer.pad_token = tokenizer.eos_token
    model = AutoModelForCausalLM.from_pretrained(args.model, device_map="auto", trust_remote_code=True)

    peft_cfg = LoraConfig(
        r=16,
        lora_alpha=32,
        lora_dropout=0.05,
        bias="none",
        task_type="CAUSAL_LM",
        target_modules=["q_proj", "k_proj", "v_proj", "o_proj"],
    )
    train_cfg = DPOConfig(
        output_dir=args.output,
        num_train_epochs=args.epochs,
        per_device_train_batch_size=2,
        gradient_accumulation_steps=4,
        learning_rate=args.lr,
        beta=0.1,
        logging_steps=5,
        save_strategy="epoch",
        bf16=True,
    )
    trainer = DPOTrainer(
        model=model,
        args=train_cfg,
        train_dataset=ds,
        processing_class=tokenizer,
        peft_config=peft_cfg,
    )
    trainer.train()
    trainer.save_model(args.output)
    print(f"[yunxi-dpo] LoRA + DPO 权重已保存至 {args.output}，可直接用 vLLM/Ollama 加载并通过 JARVIS_LLM_URL 接入！")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
