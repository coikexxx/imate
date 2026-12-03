import { useEffect, useReducer, useState } from "react";
import { api } from "../../api";
import {
  assistantNotice,
  assistantOptions,
  DEFAULT_LIMITS,
  fromForm,
  initialPanel,
  isDirty,
  LIMIT_FIELDS,
  panelReducer,
  toForm,
} from "../../lib/runtimeSettingsForm";
import type { CliConfig, CliInfo } from "../../types";
import { Select } from "../ui/Select";
import { Button, Field, inputClass } from "../ui/ui";

/** 系统设置 → 运行设置：内置助理所用 CLI 与成本护栏。 */
export function RuntimeSettingsPanel() {
  const [state, dispatch] = useReducer(panelReducer, initialPanel);
  const [clis, setClis] = useState<CliInfo[]>([]);
  const [configs, setConfigs] = useState<CliConfig[] | null>(null);
  const [reloadTick, setReloadTick] = useState(0);

  useEffect(() => {
    let disposed = false;
    api
      .getRuntimeSettings()
      .then((settings) => {
        if (!disposed) dispatch({ type: "loaded", settings });
      })
      .catch((failure) => {
        if (!disposed) dispatch({ type: "loadFailed", error: String(failure) });
      });
    api
      .listCliConfigs()
      .then((list) => {
        if (!disposed) {
          setConfigs(list);
          setClis(list);
        }
      })
      .catch(() =>
        api
          .listClis()
          .then((list) => {
            if (!disposed) {
              setConfigs(null);
              setClis(list);
            }
          })
          .catch(() => {}),
      );
    return () => {
      disposed = true;
    };
  }, [reloadTick]);

  async function save() {
    if (state.phase !== "ready" || state.saving) return;
    const parsed = fromForm(state.form);
    if (!parsed.ok) {
      dispatch({ type: "saveFailed", error: parsed.error });
      return;
    }
    dispatch({ type: "saveStarted" });
    try {
      dispatch({ type: "saved", settings: await api.saveRuntimeSettings(parsed.settings) });
    } catch (failure) {
      dispatch({ type: "saveFailed", error: String(failure) });
    }
  }

  async function resetCorrupted() {
    try {
      dispatch({
        type: "loaded",
        settings: await api.saveRuntimeSettings({ assistantCli: null, limits: DEFAULT_LIMITS }),
      });
    } catch (failure) {
      dispatch({ type: "loadFailed", error: String(failure) });
    }
  }

  if (state.phase === "loading") return <p className="text-sm text-ink-secondary">正在读取运行设置…</p>;
  if (state.phase === "load_failed") {
    return (
      <div className="space-y-3">
        <p role="alert" className="rounded-lg border border-danger-border bg-danger-soft px-3 py-2 text-sm text-danger">
          {state.error}
        </p>
        <div className="flex flex-wrap gap-2">
          <Button onClick={() => setReloadTick((n) => n + 1)}>重试</Button>
          <Button variant="danger" onClick={() => void resetCorrupted()}>
            用默认值重新保存
          </Button>
        </div>
        <p className="text-xs text-ink-muted">重新保存会把助理改回自动选择、护栏改回手册默认值；进行中的指令不受影响。</p>
      </div>
    );
  }

  const { form, saved, saving, error, savedTick } = state;
  const dirty = isDirty(saved, form);
  const notice = assistantNotice(clis, configs, form.assistantCli);
  const edit = (patch: Partial<typeof form>) => dispatch({ type: "edit", form: { ...form, ...patch } });

  return (
    <div className="space-y-6">
      <section className="space-y-3">
        <div>
          <h3 className="text-sm font-medium text-ink">内置助理</h3>
          <p className="mt-0.5 text-xs text-ink-secondary">起草规章和人设时使用的 CLI，保存后从下一次起草生效</p>
        </div>
        <Field label="助理使用的 CLI">
          <Select
            aria-label="助理使用的 CLI"
            disabled={saving}
            value={form.assistantCli}
            options={assistantOptions(clis, configs, form.assistantCli)}
            onChange={(assistantCli) => edit({ assistantCli })}
          />
        </Field>
        <p
          role={notice.tone === "warning" ? "alert" : "status"}
          className={`text-xs ${notice.tone === "warning" ? "text-warn" : "text-ink-muted"}`}
        >
          {notice.text}
        </p>
      </section>

      <section className="space-y-4 border-t border-line pt-6">
        <div>
          <h3 className="text-sm font-medium text-ink">成本与回合预算护栏</h3>
          <p className="mt-0.5 text-xs text-ink-secondary">团队指令在开始时冻结这些值；点名和助理起草每次启动时读取最新超时</p>
        </div>
        <div className="grid gap-4 md:grid-cols-2">
          {LIMIT_FIELDS.filter((f) => f.unit !== "分钟").map((field) => (
            <label key={field.key} className="block space-y-1.5">
              <span className="block text-[13px] font-medium text-ink-secondary">{field.label}</span>
              <span className="flex items-center gap-2">
                <input
                  className={`${inputClass} tabular-nums`}
                  inputMode={field.integer ? "numeric" : "decimal"}
                  aria-label={field.label}
                  disabled={saving}
                  value={form.limits[field.key]}
                  onChange={(event) => edit({ limits: { ...form.limits, [field.key]: event.target.value } })}
                />
                <span className="shrink-0 rounded-md bg-surface-subtle px-2 py-1 text-xs text-ink-secondary">
                  {field.unit}
                </span>
              </span>
              <span className="block text-xs leading-5 text-ink-muted">{field.hint}</span>
            </label>
          ))}
          <label className="block space-y-1.5">
            <span className="block text-[13px] font-medium text-ink-secondary">单条指令已报告费用上限（可选）</span>
            <span className="flex items-center gap-2">
              <input
                className={`${inputClass} tabular-nums`}
                inputMode="decimal"
                aria-label="单条指令已报告费用上限（可选）"
                placeholder="不限制，例如 2.00"
                disabled={saving}
                value={form.maxCostUsd}
                onChange={(event) => edit({ maxCostUsd: event.target.value })}
              />
              <span className="shrink-0 rounded-md bg-surface-subtle px-2 py-1 text-xs text-ink-secondary">
                USD
              </span>
            </span>
            <span className="block text-xs leading-5 text-ink-muted">
              留空表示不限制，支持 0.01 到 10000 美元；仅按各 CLI 回合结束后已报告的美元费用在下一回合前熔断，不估算未报告费用；新指令开始时冻结
            </span>
          </label>
        </div>

        <details className="rounded-xl border border-line bg-surface-subtle/40 px-4 py-3">
          <summary className="cursor-pointer select-none text-xs font-medium text-ink-secondary hover:text-ink">
            高级超时参数（空闲与工具时长阈值，共 5 项，一般保持默认即可）
          </summary>
          <div className="mt-4 grid gap-4 md:grid-cols-2">
            {LIMIT_FIELDS.filter((f) => f.unit === "分钟").map((field) => (
              <label key={field.key} className="block space-y-1.5">
                <span className="block text-[13px] font-medium text-ink-secondary">{field.label}</span>
                <span className="flex items-center gap-2">
                  <input
                    className={`${inputClass} tabular-nums`}
                    inputMode={field.integer ? "numeric" : "decimal"}
                    aria-label={field.label}
                    disabled={saving}
                    value={form.limits[field.key]}
                    onChange={(event) => edit({ limits: { ...form.limits, [field.key]: event.target.value } })}
                  />
                  <span className="shrink-0 rounded-md bg-surface-subtle px-2 py-1 text-xs text-ink-secondary">
                    {field.unit}
                  </span>
                </span>
                <span className="block text-xs leading-5 text-ink-muted">{field.hint}</span>
              </label>
            ))}
          </div>
        </details>
      </section>

      {error && (
        <p role="alert" className="rounded-lg border border-danger-border bg-danger-soft px-3 py-2 text-sm text-danger">
          {error}
        </p>
      )}
      {!error && savedTick > 0 && !dirty && (
        <p role="status" className="text-sm font-medium text-accent">
          已保存。护栏从下一条新指令生效，助理从下一次起草生效
        </p>
      )}
      <div className="flex flex-wrap justify-end gap-2 border-t border-line pt-4">
        <Button
          disabled={saving}
          onClick={() => edit({ maxCostUsd: "", limits: toForm({ assistantCli: null, limits: DEFAULT_LIMITS }).limits })}
        >
          恢复护栏默认值
        </Button>
        <Button variant="primary" disabled={saving || !dirty} onClick={() => void save()}>
          {saving ? "正在保存…" : "保存运行设置"}
        </Button>
      </div>
    </div>
  );
}
