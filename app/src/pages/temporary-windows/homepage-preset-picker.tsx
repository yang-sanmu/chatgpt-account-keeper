import { useEffect, useMemo, useRef, useState } from "react";
import { Loader2, Plus, X } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { cn } from "@/lib/utils";
import type { TemporaryWindowHomepagePreset } from "@/ipc/generated";

export interface BuiltinHomepagePreset {
  id: string;
  label: string;
  url: string;
}

export const BUILTIN_HOMEPAGE_PRESETS: readonly BuiltinHomepagePreset[] = [
  { id: "builtin_chatgpt", label: "ChatGPT", url: "https://chatgpt.com/" },
  { id: "builtin_google", label: "Google", url: "https://www.google.com/" },
  { id: "builtin_claude", label: "Claude", url: "https://claude.ai/" },
];

export function normalizeOptionalHomepage(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed) return "";
  try {
    const url = new URL(trimmed);
    if (
      !["http:", "https:"].includes(url.protocol) ||
      url.username ||
      url.password ||
      url.href.length > 4096
    ) {
      return null;
    }
    return url.href;
  } catch {
    return null;
  }
}

export function isValidOptionalHomepage(raw: string): boolean {
  return normalizeOptionalHomepage(raw) !== null;
}

interface HomepagePresetPickerProps {
  id: string;
  label?: string;
  value: string;
  onChange: (next: string) => void;
  customPresets: readonly TemporaryWindowHomepagePreset[];
  onAddPreset: (input: { label?: string; url: string }) => Promise<void>;
  onRemovePreset: (id: string) => Promise<void>;
  disabled?: boolean;
  compact?: boolean;
}

export function HomepagePresetPicker({
  id,
  label = "默认主页",
  value,
  onChange,
  customPresets,
  onAddPreset,
  onRemovePreset,
  disabled = false,
  compact = false,
}: HomepagePresetPickerProps) {
  const [adding, setAdding] = useState(false);
  const [presetLabel, setPresetLabel] = useState("");
  const [presetUrl, setPresetUrl] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const [removingId, setRemovingId] = useState<string | null>(null);
  const mountedRef = useRef(true);
  const editVersionRef = useRef(0);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const updateHomepage = (next: string) => {
    editVersionRef.current += 1;
    onChange(next);
  };

  const normalizedValue = useMemo(() => normalizeOptionalHomepage(value), [value]);
  const currentUrlKey = normalizedValue ? normalizedValue.toLocaleLowerCase() : "";
  const isValueValid = normalizedValue !== null;

  const existingUrlKeys = useMemo(() => {
    const keys = new Set<string>();
    for (const preset of BUILTIN_HOMEPAGE_PRESETS) {
      keys.add(preset.url.toLocaleLowerCase());
    }
    for (const preset of customPresets) {
      keys.add(preset.url.toLocaleLowerCase());
    }
    return keys;
  }, [customPresets]);

  const normalizedPresetUrl = useMemo(() => {
    const trimmed = presetUrl.trim();
    if (!trimmed) return null;
    const normalized = normalizeOptionalHomepage(trimmed);
    return normalized && normalized.length > 0 ? normalized : null;
  }, [presetUrl]);

  const presetUrlDuplicated =
    normalizedPresetUrl !== null &&
    existingUrlKeys.has(normalizedPresetUrl.toLocaleLowerCase());

  const presetError = useMemo(() => {
    if (!presetUrl.trim()) return null;
    if (!normalizedPresetUrl) return "请输入有效的 HTTP/HTTPS 网址（不能包含用户名或密码）";
    if (presetUrlDuplicated) return "该网址已存在于预选项中";
    if (presetLabel.trim().length > 40) return "预设名称不能超过 40 个字符";
    return null;
  }, [presetUrl, normalizedPresetUrl, presetUrlDuplicated, presetLabel]);

  const openAddForm = () => {
    const candidate =
      normalizedValue &&
      normalizedValue.length > 0 &&
      !existingUrlKeys.has(normalizedValue.toLocaleLowerCase())
        ? normalizedValue
        : "";
    setPresetUrl(candidate);
    setPresetLabel("");
    setAdding(true);
  };

  const handleConfirmAdd = async () => {
    if (disabled || submitting || !normalizedPresetUrl || presetUrlDuplicated) return;
    const versionAtSubmit = editVersionRef.current;
    setSubmitting(true);
    try {
      const trimmedLabel = presetLabel.trim();
      await onAddPreset({
        ...(trimmedLabel ? { label: trimmedLabel } : {}),
        url: normalizedPresetUrl,
      });
      if (!mountedRef.current) return;
      // 仅在当前组件仍在挂载且等待期间用户未手动改过主页时，自动应用刚保存的新预设。
      if (editVersionRef.current === versionAtSubmit) {
        onChange(normalizedPresetUrl);
      }
      setAdding(false);
      setPresetLabel("");
      setPresetUrl("");
    } catch {
      // 错误已由调用方通知提示，保留输入供修改重试。
    } finally {
      if (mountedRef.current) setSubmitting(false);
    }
  };

  const handleRemove = async (presetId: string) => {
    if (disabled || removingId) return;
    setRemovingId(presetId);
    try {
      await onRemovePreset(presetId);
    } finally {
      if (mountedRef.current) setRemovingId(null);
    }
  };

  return (
    <div className={cn(compact ? "space-y-1.5" : "space-y-2")}>
      <div className="flex items-center justify-between gap-2">
        <Label htmlFor={id} className={cn(compact && "text-xs")}>
          {label}
        </Label>
        <span className="text-2xs text-muted">留空打开 Chrome 新标签页</span>
      </div>

      <div className="relative">
        <Input
          id={id}
          type="text"
          inputMode="url"
          disabled={disabled}
          maxLength={4096}
          value={value}
          onChange={(event) => updateHomepage(event.target.value)}
          placeholder="留空则打开 Chrome 新标签页"
          className={cn(
            "font-mono",
            compact ? "h-8 text-xs" : "text-xs",
            value && !disabled && "pr-7"
          )}
        />
        {value && !disabled && (
          <button
            type="button"
            aria-label="清空默认主页"
            title="留空（打开 Chrome 新标签页）"
            onClick={() => updateHomepage("")}
            className="absolute right-2 top-1/2 -translate-y-1/2 text-muted hover:text-primary"
          >
            <X className="size-3.5" />
          </button>
        )}
      </div>

      {!isValueValid && (
        <p role="alert" className="text-2xs text-danger">
          请输入有效的 HTTP/HTTPS 网址（不能包含用户名或密码），或留空打开新标签页
        </p>
      )}

      <div className="flex flex-wrap items-center gap-1.5">
        <button
          type="button"
          disabled={disabled}
          onClick={() => updateHomepage("")}
          className={cn(
            "rounded-chip border px-2 py-0.5 text-2xs transition-colors disabled:opacity-50",
            value.trim() === ""
              ? "border-accent bg-accent-soft text-accent font-medium"
              : "border-subtle bg-panel text-secondary hover:bg-hover hover:text-primary"
          )}
        >
          新标签页（留空）
        </button>

        {BUILTIN_HOMEPAGE_PRESETS.map((preset) => {
          const active = currentUrlKey === preset.url.toLocaleLowerCase();
          return (
            <button
              key={preset.id}
              type="button"
              disabled={disabled}
              title={preset.url}
              onClick={() => updateHomepage(preset.url)}
              className={cn(
                "rounded-chip border px-2 py-0.5 text-2xs transition-colors disabled:opacity-50",
                active
                  ? "border-accent bg-accent-soft text-accent font-medium"
                  : "border-subtle bg-panel text-secondary hover:bg-hover hover:text-primary"
              )}
            >
              {preset.label}
            </button>
          );
        })}

        {customPresets.map((preset) => {
          const active = currentUrlKey === preset.url.toLocaleLowerCase();
          const isRemoving = removingId === preset.id;
          return (
            <span
              key={preset.id}
              className={cn(
                "inline-flex max-w-full items-center rounded-chip border text-2xs transition-colors",
                active
                  ? "border-accent bg-accent-soft text-accent font-medium"
                  : "border-subtle bg-panel text-secondary"
              )}
            >
              <button
                type="button"
                disabled={disabled || isRemoving}
                title={preset.url}
                onClick={() => updateHomepage(preset.url)}
                className="max-w-[140px] truncate px-2 py-0.5 hover:text-primary disabled:opacity-50"
              >
                {preset.label}
              </button>
              <button
                type="button"
                disabled={disabled || isRemoving}
                aria-label={`删除主页预设 ${preset.label}`}
                title="删除此预设"
                onClick={() => void handleRemove(preset.id)}
                className="pr-1.5 pl-0.5 py-0.5 text-muted hover:text-danger disabled:opacity-50"
              >
                {isRemoving ? (
                  <Loader2 className="size-2.5 animate-spin" />
                ) : (
                  <X className="size-2.5" />
                )}
              </button>
            </span>
          );
        })}

        {!adding && (
          <button
            type="button"
            disabled={disabled || customPresets.length >= 50}
            onClick={openAddForm}
            className="inline-flex items-center gap-0.5 rounded-chip border border-dashed border-line bg-sunken/50 px-2 py-0.5 text-2xs text-secondary transition-colors hover:border-accent/60 hover:text-primary disabled:opacity-50"
          >
            <Plus className="size-2.5" />
            添加预设
          </button>
        )}
      </div>

      {adding && !disabled && (
        <div className="space-y-1.5 rounded-control border border-subtle bg-sunken/50 p-2">
          <div className="grid grid-cols-1 gap-1.5 sm:grid-cols-[120px_1fr]">
            <Input
              type="text"
              aria-label="预设名称"
              maxLength={40}
              disabled={submitting}
              value={presetLabel}
              onChange={(event) => setPresetLabel(event.target.value)}
              onKeyDown={(event) => {
                if (event.nativeEvent.isComposing || event.keyCode === 229) return;
                if (event.key === "Enter") {
                  event.preventDefault();
                  void handleConfirmAdd();
                }
              }}
              placeholder="名称（可选）"
              className="h-7 text-xs"
            />
            <Input
              type="text"
              inputMode="url"
              aria-label="预设网址"
              maxLength={4096}
              disabled={submitting}
              value={presetUrl}
              onChange={(event) => setPresetUrl(event.target.value)}
              onKeyDown={(event) => {
                if (event.nativeEvent.isComposing || event.keyCode === 229) return;
                if (event.key === "Enter") {
                  event.preventDefault();
                  void handleConfirmAdd();
                }
              }}
              placeholder="https://example.com/"
              className="h-7 font-mono text-xs"
            />
          </div>
          {presetError && (
            <p role="alert" className="text-2xs text-danger">
              {presetError}
            </p>
          )}
          <div className="flex items-center justify-end gap-1.5">
            <Button
              type="button"
              size="sm"
              variant="ghost"
              disabled={submitting}
              onClick={() => {
                setAdding(false);
                setPresetLabel("");
                setPresetUrl("");
              }}
              className="h-6 px-2 text-2xs"
            >
              取消
            </Button>
            <Button
              type="button"
              size="sm"
              disabled={submitting || !normalizedPresetUrl || presetUrlDuplicated}
              onClick={() => void handleConfirmAdd()}
              className="h-6 px-2.5 text-2xs"
            >
              {submitting && <Loader2 className="size-3 animate-spin" />}
              保存预设
            </Button>
          </div>
        </div>
      )}
    </div>
  );
}
