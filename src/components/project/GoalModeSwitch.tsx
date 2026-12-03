import { useEffect, useId, useState } from "react";
import { api } from "../../api";
import { Switch } from "../ui/Switch";

interface Props {
  projectId: string;
  disabled?: boolean;
}

/** 项目级「长任务免确认推进」（类 /goal 免阻断锁定）开关。独立管理自身状态，不影响父级 Hook 顺序。 */
export function GoalModeSwitch({ projectId, disabled = false }: Props) {
  const [enabled, setEnabled] = useState(false);
  const [saving, setSaving] = useState(false);
  const tipId = useId();

  useEffect(() => {
    let disposed = false;
    api
      .getProjectGoalMode(projectId)
      .then((value) => {
        if (!disposed) setEnabled(Boolean(value));
      })
      .catch(() => {
        if (!disposed) setEnabled(false);
      });
    return () => {
      disposed = true;
    };
  }, [projectId]);

  async function toggle(next: boolean) {
    setSaving(true);
    setEnabled(next);
    try {
      const saved = await api.saveProjectGoalMode(projectId, next);
      setEnabled(saved);
    } catch {
      setEnabled(!next);
    } finally {
      setSaving(false);
    }
  }

  return (
    <span className="inline-flex items-center gap-1.5">
      <Switch
        checked={enabled}
        disabled={disabled || saving}
        label="长任务免确认推进"
        onChange={(next) => void toggle(next)}
      />
      <span>长任务免确认推进</span>
      <span className="group relative inline-flex">
        <button
          type="button"
          aria-label="关于长任务免确认推进"
          aria-describedby={tipId}
          className="inline-flex size-4 items-center justify-center rounded-full border border-line-strong text-[10px] leading-none text-ink-muted hover:border-ink-secondary hover:text-ink"
        >
          ?
        </button>
        <div
          id={tipId}
          role="tooltip"
          className="pointer-events-none invisible absolute bottom-full right-0 z-20 mb-2 w-72 rounded-xl border border-line bg-surface p-3 text-left text-xs leading-5 text-ink-secondary shadow-md group-focus-within:visible group-hover:visible"
        >
          <p>
            开启后类似 CLI 的 <code>/goal</code> 模式：组长在路线取舍、协作模式选择（独立出方案 / 顾问 / 审查）时不再弹出选项确认卡阻断流程，而是自动采纳推荐方案一鼓作气推进到底。
          </p>
          <p className="mt-1">开关仅在新建指令时快照冻结；权限受阻、回合上限或费用上限仍照常保护。</p>
        </div>
      </span>
    </span>
  );
}
