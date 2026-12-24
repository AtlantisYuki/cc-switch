import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  CustomAgentSourcesSection,
  effectiveCustomProviderName,
} from "@/components/settings/sections/CustomAgentSourcesSection";
import type { SettingsFormState } from "@/hooks/useSettings";
import type { CustomAgentSource } from "@/types";

const testCustomAgentSourceMock = vi.hoisted(() => vi.fn());
const selectConfigDirectoryMock = vi.hoisted(() => vi.fn());
const syncSessionUsageMock = vi.hoisted(() => vi.fn());

vi.mock("@/lib/api", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@/lib/api")>();
  return {
    ...actual,
    settingsApi: {
      ...actual.settingsApi,
      testCustomAgentSource: (...args: unknown[]) =>
        testCustomAgentSourceMock(...args),
      selectConfigDirectory: (...args: unknown[]) =>
        selectConfigDirectoryMock(...args),
    },
    usageApi: {
      ...actual.usageApi,
      syncSessionUsage: (...args: unknown[]) => syncSessionUsageMock(...args),
    },
  };
});

vi.mock("sonner", () => ({
  toast: {
    success: vi.fn(),
    error: vi.fn(),
    warning: vi.fn(),
  },
}));

const makeSettings = (
  customAgentSources: CustomAgentSource[] = [],
): SettingsFormState => ({
  showInTray: true,
  minimizeToTrayOnClose: true,
  language: "zh",
  customAgentSources,
});

const renderSection = (
  sources: CustomAgentSource[] = [],
  onAutoSave = vi.fn().mockResolvedValue(true),
) => {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return {
    onAutoSave,
    ...render(
      <QueryClientProvider client={queryClient}>
        <CustomAgentSourcesSection
          settings={makeSettings(sources)}
          isSaving={false}
          onAutoSave={onAutoSave}
        />
      </QueryClientProvider>,
    ),
  };
};

describe("CustomAgentSourcesSection", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    syncSessionUsageMock.mockResolvedValue({
      imported: 0,
      skipped: 0,
      filesScanned: 0,
      suspectedDuplicates: 0,
      deferredFiles: 0,
      errors: [],
    });
  });

  it("computes default provider name as {appName}-{parserType} unless explicitly overridden", () => {
    expect(
      effectiveCustomProviderName({
        id: "1",
        appName: "my-agent",
        parserType: "agy",
        logDir: "/tmp/agy",
        enabled: true,
      }),
    ).toBe("my-agent-agy");
    expect(
      effectiveCustomProviderName({
        id: "2",
        appName: "my-agent",
        providerName: "custom-provider",
        parserType: "claude",
        logDir: "/tmp/claude",
        enabled: true,
      }),
    ).toBe("custom-provider");
  });

  it("opens add dialog, applies preset pattern, runs test scan, and saves source", async () => {
    const user = userEvent.setup();
    testCustomAgentSourceMock.mockResolvedValue({
      exists: true,
      resolvedDir: "/logs/agy/acct",
      effectivePattern:
        "{sessionId}/logs/transcript_full.jsonl, {sessionId}/logs/transcript.jsonl",
      matchedFiles: 4,
      samplePaths: ["sess-1/logs/transcript_full.jsonl"],
      indexFound: true,
    });

    const { onAutoSave } = renderSection();
    expect(screen.getByText("尚未配置自定义 Agent")).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "新增自定义 Agent" }));
    await user.type(screen.getByLabelText("应用标签名"), "my-agent");
    await user.type(screen.getByLabelText("日志根目录"), "/logs/agy/acct");
    await user.click(
      screen.getByRole("button", { name: "无 .system_generated" }),
    );

    await user.click(screen.getByRole("button", { name: "测试扫描" }));
    expect(await screen.findByText("匹配到 4 个日志文件")).toBeInTheDocument();
    expect(
      screen.getByText("sess-1/logs/transcript_full.jsonl"),
    ).toBeInTheDocument();
    expect(screen.getByText("已检测到索引文件")).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(onAutoSave).toHaveBeenCalledTimes(1));

    const saved = onAutoSave.mock.calls[0][0]
      .customAgentSources as CustomAgentSource[];
    expect(saved).toHaveLength(1);
    expect(saved[0]).toMatchObject({
      appName: "my-agent",
      parserType: "agy",
      logDir: "/logs/agy/acct",
      filePattern:
        "{sessionId}/logs/transcript_full.jsonl, {sessionId}/logs/transcript.jsonl",
      indexFile: "sessions.json",
      enabled: true,
    });
    expect(saved[0].providerName).toBeUndefined();
  });

  it("blocks saving when app tag name collides with a built-in app ID", async () => {
    const user = userEvent.setup();
    renderSection();
    await user.click(screen.getByRole("button", { name: "新增自定义 Agent" }));
    await user.type(screen.getByLabelText("应用标签名"), "Claude");
    await user.type(screen.getByLabelText("日志根目录"), "/logs/claude");

    expect(screen.getByRole("button", { name: "保存" })).toBeDisabled();
  });

  it("renders configured sources and supports toggling and deleting", async () => {
    const user = userEvent.setup();
    const initial: CustomAgentSource[] = [
      {
        id: "src-1",
        appName: "my-agent",
        parserType: "agy",
        logDir: "/logs/agy",
        filePattern: "{sessionId}/logs/transcript_full.jsonl",
        enabled: true,
      },
      {
        id: "src-2",
        appName: "my-agent",
        parserType: "claude",
        logDir: "/logs/claude",
        filePattern: "*.jsonl",
        enabled: true,
      },
    ];
    const { onAutoSave } = renderSection(initial);

    expect(screen.getByText("my-agent-agy")).toBeInTheDocument();
    expect(screen.getByText("my-agent-claude")).toBeInTheDocument();

    await user.click(screen.getByRole("switch", { name: "启用 my-agent-agy" }));
    expect(onAutoSave).toHaveBeenCalledWith({
      customAgentSources: [
        { ...initial[0], enabled: false },
        initial[1],
      ],
    });

    const deleteButtons = screen.getAllByRole("button", { name: "删除" });
    await user.click(deleteButtons[0]);
    expect(onAutoSave).toHaveBeenLastCalledWith({
      customAgentSources: [initial[1]],
    });
  });
});
