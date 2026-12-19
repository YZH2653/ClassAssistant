import { useState } from "react";

import type { SessionStatus } from "../types/session";

interface SummaryPaneProps {
  status: SessionStatus;
  summaryMarkdown: string | null;
  summaryStage: string | null;
  lastSummary: string | null;
}

// 阶段文案：区分「等待尾段定稿」与「生成总结」，让等待可解释（#8）
const STAGE_LABEL: Record<string, string> = {
  finalizing: "正在等待最后一句定稿…",
  collecting: "正在整理转写…",
  generating: "正在生成总结…",
  saving: "正在保存…",
};

export function SummaryPane({
  status,
  summaryMarkdown,
  summaryStage,
  lastSummary,
}: SummaryPaneProps) {
  const [copied, setCopied] = useState(false);

  // 空闲且无本节总结时展示留存（复位误触后仍可复制）
  const retained = status === "idle" && !summaryMarkdown ? lastSummary : null;
  const copyable = summaryMarkdown ?? retained;

  const handleCopy = async () => {
    if (!copyable) return;
    try {
      await navigator.clipboard.writeText(copyable);
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    } catch {
      setCopied(false);
    }
  };

  return (
    <section className="flex min-h-0 flex-col rounded-xl border border-slate-200 bg-white">
      <div className="flex items-center justify-between border-b border-slate-100 px-4 py-3">
        <h2 className="text-sm font-semibold text-slate-700">
          知识点总结
          {retained && <span className="ml-2 text-xs font-normal text-slate-400">留存 · 非本节</span>}
        </h2>
        <button
          className="rounded-lg border border-slate-200 px-2.5 py-1 text-xs text-slate-600 hover:bg-slate-50 disabled:cursor-not-allowed disabled:text-slate-300"
          onClick={handleCopy}
          disabled={!copyable}
        >
          {copied ? "已复制" : "复制"}
        </button>
      </div>
      <div className="flex-1 overflow-y-auto px-4 py-3 text-sm leading-7 text-slate-800">
        {status === "summarizing" && (
          <p className="text-amber-600">
            {summaryStage ? STAGE_LABEL[summaryStage] ?? summaryStage : "正在生成总结…"}
          </p>
        )}
        {!summaryMarkdown && !retained && status !== "summarizing" && (
          <p className="text-slate-400">下课后自动在这里生成本节课的知识点总结。</p>
        )}
        {summaryMarkdown && <pre className="whitespace-pre-wrap font-sans">{summaryMarkdown}</pre>}
        {retained && (
          <div>
            <p className="mb-2 text-xs text-slate-400">
              以下为上一次生成成功的总结（留存副本），并非本节课总结，点「复制」可取回。
            </p>
            <pre className="whitespace-pre-wrap font-sans text-slate-600">{retained}</pre>
          </div>
        )}
      </div>
    </section>
  );
}
