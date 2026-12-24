import { useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { useQueryClient } from "@tanstack/react-query";
import {
  AlertCircle,
  AlertTriangle,
  CheckCircle2,
  FolderOpen,
  Layers,
  Loader2,
  Pencil,
  Plus,
  SearchCheck,
  Trash2,
  X,
} from "lucide-react";
import { toast } from "@/lib/toast";
import { settingsApi, usageApi } from "@/lib/api";
import type {
  CustomAgentParserType,
  CustomAgentScanPreview,
  CustomAgentSource,
} from "@/types";
import type { SettingsFormState } from "@/hooks/useSettings";
import { Button } from "@/components/ui/button";
import { Badge } from "@/components/ui/badge";
import { Input } from "@/components/ui/input";
import { Switch } from "@/components/ui/switch";
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { SegmentedControl } from "@/components/ui/segmented-control";
import {
  SettingsBlock,
  SettingsCard,
  SettingsRow,
} from "@/components/settings/SettingsLayout";
import { cn } from "@/lib/utils";

const BUILTIN_PROVIDER_IDS = new Set([
  "all",
  "claude",
  "claude-desktop",
  "codex",
  "gemini",
  "grokbuild",
  "opencode",
  "openclaw",
  "hermes",
  "pi",
  "omp",
  "mcode",
  "kimi",
  "codebuddy",
  "dsh",
  "workbuddy",
  "zcode",
  "qoder",
  "agy",
  "copilot",
]);

const PARSER_OPTIONS: readonly {
  value: CustomAgentParserType;
  label: string;
}[] = [
  { value: "agy", label: "AGY" },
  { value: "claude", label: "Claude" },
  { value: "codex", label: "Codex" },
];

interface PatternPreset {
  key: string;
  labelKey: string;
  fallbackLabel: string;
  pattern: string;
}

const PATTERN_PRESETS: Record<CustomAgentParserType, readonly PatternPreset[]> = {
  agy: [
    {
      key: "auto",
      labelKey: "settings.customAgents.presets.auto",
      fallbackLabel: "自动兼容",
      pattern: "",
    },
    {
      key: "direct",
      labelKey: "settings.customAgents.presets.agyDirect",
      fallbackLabel: "无 .system_generated",
      pattern:
        "{sessionId}/logs/transcript_full.jsonl, {sessionId}/logs/transcript.jsonl",
    },
    {
      key: "standard",
      labelKey: "settings.customAgents.presets.agyStandard",
      fallbackLabel: "原生 brain 结构",
      pattern: "{sessionId}/.system_generated/logs/transcript_full.jsonl",
    },
  ],
  claude: [
    {
      key: "auto",
      labelKey: "settings.customAgents.presets.auto",
      fallbackLabel: "自动递归",
      pattern: "",
    },
    {
      key: "flat",
      labelKey: "settings.customAgents.presets.claudeFlat",
      fallbackLabel: "扁平目录 (*.jsonl)",
      pattern: "*.jsonl",
    },
    {
      key: "standard",
      labelKey: "settings.customAgents.presets.claudeStandard",
      fallbackLabel: "原生 projects 结构",
      pattern: "projects/*/*.jsonl",
    },
  ],
  codex: [
    {
      key: "auto",
      labelKey: "settings.customAgents.presets.auto",
      fallbackLabel: "自动递归",
      pattern: "",
    },
    {
      key: "dateDirs",
      labelKey: "settings.customAgents.presets.codexDateDirs",
      fallbackLabel: "年月日目录 (无 sessions/)",
      pattern: "*/*/*/*.jsonl, */*/*/*.jsonl.zst",
    },
    {
      key: "standard",
      labelKey: "settings.customAgents.presets.codexStandard",
      fallbackLabel: "原生 sessions 结构",
      pattern: "sessions/*/*/*/*.jsonl, sessions/*/*/*/*.jsonl.zst",
    },
  ],
};

function createEmptyDraft(): CustomAgentSource {
  const randomSuffix =
    typeof crypto !== "undefined" && typeof crypto.randomUUID === "function"
      ? crypto.randomUUID().slice(0, 8)
      : Math.random().toString(36).slice(2, 10);
  return {
    id: `custom-${Date.now().toString(36)}-${randomSuffix}`,
    appName: "",
    providerName: "",
    parserType: "agy",
    logDir: "",
    filePattern: "",
    indexFile: "sessions.json",
    enabled: true,
  };
}

export function effectiveCustomProviderName(source: CustomAgentSource): string {
  const custom = source.providerName?.trim();
  if (custom) return custom;
  const app = source.appName.trim() || "custom";
  return `${app}-${source.parserType}`;
}

function normalizeDraftForSave(draft: CustomAgentSource): CustomAgentSource {
  const providerName = draft.providerName?.trim();
  const filePattern = draft.filePattern?.trim();
  const indexFile = draft.indexFile?.trim();
  return {
    id: draft.id.trim(),
    appName: draft.appName.trim(),
    ...(providerName ? { providerName } : {}),
    parserType: draft.parserType,
    logDir: draft.logDir.trim(),
    ...(filePattern ? { filePattern } : {}),
    ...(indexFile ? { indexFile } : {}),
    enabled: draft.enabled,
  };
}

interface CustomAgentSourcesSectionProps {
  settings: SettingsFormState;
  isSaving: boolean;
  onAutoSave: (updates: Partial<SettingsFormState>) => Promise<boolean>;
}

export function CustomAgentSourcesSection({
  settings,
  isSaving,
  onAutoSave,
}: CustomAgentSourcesSectionProps) {
  const { t } = useTranslation();
  const queryClient = useQueryClient();

  const sources = useMemo(
    () => settings.customAgentSources ?? [],
    [settings.customAgentSources],
  );

  const [dialogOpen, setDialogOpen] = useState(false);
  const [editingId, setEditingId] = useState<string | null>(null);
  const [draft, setDraft] = useState<CustomAgentSource>(createEmptyDraft);
  const [isTesting, setIsTesting] = useState(false);
  const [preview, setPreview] = useState<CustomAgentScanPreview | null>(null);

  const openAddDialog = () => {
    setEditingId(null);
    setDraft(createEmptyDraft());
    setPreview(null);
    setDialogOpen(true);
  };

  const openEditDialog = (source: CustomAgentSource) => {
    setEditingId(source.id);
    setDraft({
      ...source,
      providerName: source.providerName ?? "",
      filePattern: source.filePattern ?? "",
      indexFile: source.indexFile ?? "",
    });
    setPreview(null);
    setDialogOpen(true);
  };

  const refreshSessionsAndUsage = () => {
    void queryClient.invalidateQueries({ queryKey: ["sessions"] });
    void usageApi
      .syncSessionUsage()
      .catch(() => undefined)
      .finally(() => {
        void queryClient.invalidateQueries({ queryKey: ["usage"] });
      });
  };

  const persistSources = async (next: CustomAgentSource[]) => {
    const ok = await onAutoSave({ customAgentSources: next });
    if (ok) {
      refreshSessionsAndUsage();
    }
    return ok;
  };

  const handleToggle = async (id: string, enabled: boolean) => {
    const next = sources.map((item) =>
      item.id === id ? { ...item, enabled } : item,
    );
    await persistSources(next);
  };

  const handleDelete = async (id: string) => {
    const next = sources.filter((item) => item.id !== id);
    await persistSources(next);
  };

  const handleBrowseDir = async () => {
    try {
      const picked = await settingsApi.selectConfigDirectory(
        draft.logDir.trim() || undefined,
      );
      if (picked) {
        setDraft((prev) => ({ ...prev, logDir: picked }));
        setPreview(null);
      }
    } catch (error) {
      toast.error(
        t("settings.selectFileFailed", {
          defaultValue: "选择目录失败",
        }),
        { description: String(error) },
      );
    }
  };

  const validationError = useMemo(() => {
    const appName = draft.appName.trim();
    if (!appName) {
      return t("settings.customAgents.errors.appNameRequired", {
        defaultValue: "请填写应用标签名",
      });
    }
    if (BUILTIN_PROVIDER_IDS.has(appName.toLowerCase())) {
      return t("settings.customAgents.errors.builtinCollision", {
        defaultValue: "应用标签名不能与内置应用重名",
      });
    }
    if (!draft.logDir.trim()) {
      return t("settings.customAgents.errors.logDirRequired", {
        defaultValue: "请填写或选择日志根目录",
      });
    }
    return null;
  }, [draft.appName, draft.logDir, t]);

  const handleTestScan = async () => {
    if (validationError) {
      toast.error(validationError);
      return;
    }
    setIsTesting(true);
    try {
      const result = await settingsApi.testCustomAgentSource(
        normalizeDraftForSave(draft),
      );
      setPreview(result);
    } catch (error) {
      setPreview({
        exists: false,
        resolvedDir: draft.logDir.trim(),
        effectivePattern: draft.filePattern?.trim() || "",
        matchedFiles: 0,
        samplePaths: [],
        indexFound: false,
        error: String(error),
      });
    } finally {
      setIsTesting(false);
    }
  };

  const handleSubmit = async () => {
    if (validationError) {
      toast.error(validationError);
      return;
    }
    const normalized = normalizeDraftForSave(draft);
    const next = editingId
      ? sources.map((item) => (item.id === editingId ? normalized : item))
      : [...sources, normalized];
    const ok = await persistSources(next);
    if (ok) {
      setDialogOpen(false);
    }
  };

  const autoProviderPlaceholder = `${draft.appName.trim() || "my-agent"}-${draft.parserType}`;

  return (
    <>
      <SettingsBlock
        id="app-config-custom-agents"
        className="scroll-mt-6 rounded-panel"
        title={
          <span className="flex items-center gap-2">
            <Layers className="h-4 w-4 text-fg-2" />
            {t("settings.customAgents.title", {
              defaultValue: "自定义 Agent",
            })}
          </span>
        }
        help={{
          title: t("settings.customAgents.title", {
            defaultValue: "自定义 Agent",
          }),
          body: t("settings.customAgents.description", {
            defaultValue:
              "挂载外部只读会话与用量日志目录。同名应用标签会在会话与用量页自动合并；用量供应商默认按「应用名-解析类型」拆分，模型统计按实际模型分别计量。",
          }),
        }}
        actions={
          <Button
            type="button"
            variant="solid"
            size="compact"
            disabled={isSaving}
            onClick={openAddDialog}
          >
            <Plus className="h-3.5 w-3.5" />
            {t("settings.customAgents.add", {
              defaultValue: "新增自定义 Agent",
            })}
          </Button>
        }
      >
        <SettingsCard>
          {sources.length === 0 ? (
            <SettingsRow
              label={t("settings.customAgents.emptyTitle", {
                defaultValue: "尚未配置自定义 Agent",
              })}
              description={t("settings.customAgents.emptyDescription", {
                defaultValue:
                  "可添加任意外部 AGY / Claude / Codex 日志目录并自定义路径匹配规则，只读进入会话查看与用量统计。",
              })}
            />
          ) : (
            sources.map((source) => (
              <SettingsRow
                key={source.id}
                label={
                  <span className="flex flex-wrap items-center gap-1.5">
                    <span className="font-medium text-fg-1">
                      {source.appName}
                    </span>
                    <Badge variant="secondary" className="text-[11px] font-normal">
                      {effectiveCustomProviderName(source)}
                    </Badge>
                    <Badge variant="outline" className="text-[11px] uppercase">
                      {source.parserType}
                    </Badge>
                  </span>
                }
                description={
                  <div className="space-y-0.5">
                    <div className="font-mono text-[11px] text-fg-2">
                      {source.logDir}
                    </div>
                    <div className="text-[11px] text-fg-3">
                      {t("settings.customAgents.patternSummary", {
                        defaultValue: "匹配规则：{{pattern}}",
                        pattern:
                          source.filePattern?.trim() ||
                          t("settings.customAgents.presets.auto", {
                            defaultValue: "自动兼容",
                          }),
                      })}
                      {source.indexFile?.trim()
                        ? ` · ${t("settings.customAgents.indexSummary", {
                            defaultValue: "索引：{{file}}",
                            file: source.indexFile.trim(),
                          })}`
                        : ""}
                    </div>
                  </div>
                }
                control={
                  <div className="flex items-center gap-1.5">
                    <Switch
                      checked={source.enabled}
                      disabled={isSaving}
                      aria-label={t("settings.customAgents.toggleAria", {
                        defaultValue: "启用 {{name}}",
                        name: effectiveCustomProviderName(source),
                      })}
                      onCheckedChange={(checked) =>
                        void handleToggle(source.id, checked)
                      }
                    />
                    <Button
                      type="button"
                      variant="ghost"
                      size="compact"
                      disabled={isSaving}
                      aria-label={t("common.edit", { defaultValue: "编辑" })}
                      onClick={() => openEditDialog(source)}
                    >
                      <Pencil className="h-3.5 w-3.5" />
                    </Button>
                    <Button
                      type="button"
                      variant="ghost"
                      size="compact"
                      disabled={isSaving}
                      aria-label={t("common.delete", { defaultValue: "删除" })}
                      onClick={() => void handleDelete(source.id)}
                    >
                      <Trash2 className="h-3.5 w-3.5 text-destructive" />
                    </Button>
                  </div>
                }
              />
            ))
          )}
        </SettingsCard>
      </SettingsBlock>

      <Dialog open={dialogOpen} onOpenChange={setDialogOpen}>
        <DialogContent className="max-w-xl">
          <DialogHeader className="border-b border-border pb-4">
            <div className="flex items-start justify-between gap-3">
              <div className="flex items-start gap-3">
                <div className="mt-0.5 flex h-8 w-8 shrink-0 items-center justify-center rounded-control bg-action-soft text-action-text">
                  <Layers className="h-4 w-4" />
                </div>
                <div className="space-y-1">
                  <DialogTitle>
                    {editingId
                      ? t("settings.customAgents.editTitle", {
                          defaultValue: "编辑自定义 Agent",
                        })
                      : t("settings.customAgents.addTitle", {
                          defaultValue: "新增自定义 Agent",
                        })}
                  </DialogTitle>
                  <DialogDescription className="text-caption leading-relaxed text-fg-2">
                    {t("settings.customAgents.dialogDescription", {
                      defaultValue:
                        "只读扫描本地日志目录，不修改源文件。同名标签自动合并，供应商默认按「应用名-类型」分开统计。",
                    })}
                  </DialogDescription>
                </div>
              </div>
              <DialogClose asChild>
                <button
                  type="button"
                  aria-label={t("common.close", { defaultValue: "关闭" })}
                  className="inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-control text-fg-3 transition-colors hover:bg-subtle hover:text-fg-1"
                >
                  <X className="h-4 w-4" />
                </button>
              </DialogClose>
            </div>
          </DialogHeader>

          <div className="min-h-0 flex-auto space-y-5 overflow-y-auto px-6 py-5">
            {/* 应用标签名 + 供应商名称（双列） */}
            <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
              <div className="space-y-1.5">
                <label
                  htmlFor="custom-agent-app-name"
                  className="block text-body font-medium text-fg-1"
                >
                  {t("settings.customAgents.fields.appName", {
                    defaultValue: "应用标签名",
                  })}
                </label>
                <Input
                  id="custom-agent-app-name"
                  value={draft.appName}
                  aria-invalid={
                    Boolean(draft.appName.trim()) &&
                    BUILTIN_PROVIDER_IDS.has(draft.appName.trim().toLowerCase())
                  }
                  placeholder={t("settings.customAgents.placeholders.appName", {
                    defaultValue: "例如：my-agent",
                  })}
                  onChange={(e) => {
                    setDraft((prev) => ({ ...prev, appName: e.target.value }));
                    setPreview(null);
                  }}
                />
                {Boolean(draft.appName.trim()) &&
                BUILTIN_PROVIDER_IDS.has(draft.appName.trim().toLowerCase()) ? (
                  <p className="text-caption text-danger-text">
                    {t("settings.customAgents.errors.builtinCollision", {
                      defaultValue: "应用标签名不能与内置应用重名",
                    })}
                  </p>
                ) : (
                  <p className="text-caption text-fg-3">
                    {t("settings.customAgents.hints.appName", {
                      defaultValue: "同名配置会合并显示在同一应用标签下",
                    })}
                  </p>
                )}
              </div>

              <div className="space-y-1.5">
                <div className="flex items-center justify-between gap-2">
                  <label
                    htmlFor="custom-agent-provider-name"
                    className="block text-body font-medium text-fg-1"
                  >
                    {t("settings.customAgents.fields.providerName", {
                      defaultValue: "供应商名称",
                    })}
                  </label>
                  <span className="text-caption text-fg-3">
                    {t("settings.customAgents.optional", { defaultValue: "可选" })}
                  </span>
                </div>
                <Input
                  id="custom-agent-provider-name"
                  value={draft.providerName ?? ""}
                  placeholder={autoProviderPlaceholder}
                  onChange={(e) =>
                    setDraft((prev) => ({
                      ...prev,
                      providerName: e.target.value,
                    }))
                  }
                />
                <p className="text-caption text-fg-3">
                  {t("settings.customAgents.hints.providerName", {
                    defaultValue: "留空自动使用「{{fallback}}」分开统计",
                    fallback: autoProviderPlaceholder,
                  })}
                </p>
              </div>
            </div>

            {/* 解析类型（原生 v7 分段控件） */}
            <div className="space-y-1.5">
              <div className="text-body font-medium text-fg-1">
                {t("settings.customAgents.fields.parserType", {
                  defaultValue: "解析类型",
                })}
              </div>
              <SegmentedControl
                aria-label={t("settings.customAgents.fields.parserType", {
                  defaultValue: "解析类型",
                })}
                size="md"
                className="flex w-full"
                value={draft.parserType}
                onValueChange={(nextType) => {
                  setDraft((prev) => ({
                    ...prev,
                    parserType: nextType,
                  }));
                  setPreview(null);
                }}
                items={PARSER_OPTIONS.map((opt) => ({
                  value: opt.value,
                  label: opt.label,
                  className: "flex-1",
                }))}
              />
            </div>

            {/* 日志根目录 */}
            <div className="space-y-1.5">
              <label
                htmlFor="custom-agent-log-dir"
                className="block text-body font-medium text-fg-1"
              >
                {t("settings.customAgents.fields.logDir", {
                  defaultValue: "日志根目录",
                })}
              </label>
              <div className="flex items-center gap-2">
                <Input
                  id="custom-agent-log-dir"
                  value={draft.logDir}
                  placeholder={t("settings.customAgents.placeholders.logDir", {
                    defaultValue: "输入或选择本地日志目录路径",
                  })}
                  className="min-w-0 flex-1 font-mono text-xs"
                  onChange={(e) => {
                    setDraft((prev) => ({ ...prev, logDir: e.target.value }));
                    setPreview(null);
                  }}
                />
                <Button
                  type="button"
                  variant="neutral"
                  size="regular"
                  className="shrink-0"
                  onClick={() => void handleBrowseDir()}
                >
                  <FolderOpen className="h-4 w-4" />
                  {t("settings.browse", { defaultValue: "浏览" })}
                </Button>
              </div>
            </div>

            {/* 高级路径匹配与元数据索引卡片 */}
            <div className="space-y-3.5 rounded-panel border border-border bg-subtle p-4">
              <div className="flex items-center justify-between gap-2">
                <span className="text-caption font-semibold text-fg-2">
                  {t("settings.customAgents.advancedGroup", {
                    defaultValue: "路径匹配与元数据索引",
                  })}
                </span>
                <span className="text-caption text-fg-3">
                  {t("settings.customAgents.optional", { defaultValue: "可选" })}
                </span>
              </div>

              {/* 文件匹配规则 */}
              <div className="space-y-2">
                <label
                  htmlFor="custom-agent-file-pattern"
                  className="block text-body font-medium text-fg-1"
                >
                  {t("settings.customAgents.fields.filePattern", {
                    defaultValue: "文件匹配模式",
                  })}
                </label>
                <Input
                  id="custom-agent-file-pattern"
                  value={draft.filePattern ?? ""}
                  placeholder={t(
                    "settings.customAgents.placeholders.filePattern",
                    {
                      defaultValue:
                        "留空自动兼容；支持 *、**、{sessionId}，多条用逗号分隔",
                    },
                  )}
                  className="bg-surface font-mono text-xs"
                  onChange={(e) => {
                    setDraft((prev) => ({
                      ...prev,
                      filePattern: e.target.value,
                    }));
                    setPreview(null);
                  }}
                />
                <div className="flex flex-wrap gap-1.5">
                  {PATTERN_PRESETS[draft.parserType].map((preset) => {
                    const active =
                      (draft.filePattern ?? "").trim() === preset.pattern;
                    return (
                      <button
                        key={preset.key}
                        type="button"
                        aria-pressed={active}
                        className={cn(
                          "rounded-full border px-2.5 py-1 text-caption transition-colors",
                          active
                            ? "border-action bg-action-soft font-medium text-action-text"
                            : "border-border-strong bg-surface text-fg-2 hover:text-fg-1",
                        )}
                        onClick={() => {
                          setDraft((prev) => ({
                            ...prev,
                            filePattern: preset.pattern,
                          }));
                          setPreview(null);
                        }}
                      >
                        {t(preset.labelKey, {
                          defaultValue: preset.fallbackLabel,
                        })}
                      </button>
                    );
                  })}
                </div>
              </div>

              {/* 元数据索引文件 */}
              <div className="space-y-1.5">
                <label
                  htmlFor="custom-agent-index-file"
                  className="block text-body font-medium text-fg-1"
                >
                  {t("settings.customAgents.fields.indexFile", {
                    defaultValue: "元数据索引文件",
                  })}
                </label>
                <Input
                  id="custom-agent-index-file"
                  value={draft.indexFile ?? ""}
                  placeholder="sessions.json"
                  className="bg-surface font-mono text-xs"
                  onChange={(e) => {
                    setDraft((prev) => ({
                      ...prev,
                      indexFile: e.target.value,
                    }));
                    setPreview(null);
                  }}
                />
                <p className="text-caption text-fg-3">
                  {t("settings.customAgents.hints.indexFile", {
                    defaultValue:
                      "根目录下若存在该 JSON 文件，会自动补充会话标题与项目目录；不存在则忽略。",
                  })}
                </p>
              </div>
            </div>

            {/* 测试扫描结果 */}
            {preview && (
              <div
                className={cn(
                  "rounded-control border p-3.5 text-caption",
                  preview.error
                    ? "border-danger bg-danger-soft text-danger-text"
                    : preview.matchedFiles > 0
                      ? "border-success bg-success-soft text-success-text"
                      : "border-warning bg-warning-soft text-warning-text",
                )}
              >
                <div className="flex items-center gap-2 font-medium">
                  {preview.error ? (
                    <AlertCircle className="h-4 w-4 shrink-0" />
                  ) : preview.matchedFiles > 0 ? (
                    <CheckCircle2 className="h-4 w-4 shrink-0" />
                  ) : (
                    <AlertTriangle className="h-4 w-4 shrink-0" />
                  )}
                  <span className="min-w-0 flex-1">
                    {preview.error
                      ? preview.error
                      : t("settings.customAgents.previewMatched", {
                          defaultValue: "匹配到 {{count}} 个日志文件",
                          count: preview.matchedFiles,
                        })}
                  </span>
                  {preview.indexFound && (
                    <Badge
                      variant="secondary"
                      className="shrink-0 bg-surface text-[11px] text-fg-1"
                    >
                      {t("settings.customAgents.indexDetected", {
                        defaultValue: "已检测到索引文件",
                      })}
                    </Badge>
                  )}
                </div>
                {preview.samplePaths.length > 0 && (
                  <ul className="mt-2 space-y-1 rounded-control bg-surface px-2.5 py-2 font-mono text-[11px] text-fg-2">
                    {preview.samplePaths.slice(0, 5).map((sample) => (
                      <li key={sample} className="truncate">
                        {sample}
                      </li>
                    ))}
                  </ul>
                )}
              </div>
            )}
          </div>

          <DialogFooter className="justify-between gap-3 border-t border-border px-6 py-4">
            <Button
              type="button"
              variant="neutral"
              disabled={isTesting || isSaving}
              onClick={() => void handleTestScan()}
            >
              {isTesting ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : (
                <SearchCheck className="h-3.5 w-3.5" />
              )}
              {t("settings.customAgents.testScan", {
                defaultValue: "测试扫描",
              })}
            </Button>
            <div className="flex items-center gap-2">
              <Button
                type="button"
                variant="neutral"
                onClick={() => setDialogOpen(false)}
              >
                {t("common.cancel", { defaultValue: "取消" })}
              </Button>
              <Button
                type="button"
                variant="solid"
                disabled={isSaving || Boolean(validationError)}
                onClick={() => void handleSubmit()}
              >
                {isSaving && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
                {t("common.save", { defaultValue: "保存" })}
              </Button>
            </div>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </>
  );
}
