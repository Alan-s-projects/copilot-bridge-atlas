vi.mock("@/hooks/useClaudeMappings", () => ({
  useClaudeMappings: () => ({ count: mocks.mappingCount }),
}));
import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import App from "@/App";
import { createTestQueryClient } from "../utils/testQueryClient";
const mocks = vi.hoisted(() => ({
  mappingCount: undefined as number | undefined,
  autoSaveSettings: vi.fn().mockResolvedValue(true),
  getAvailableReleaseVersion: vi.fn(),
  providers: vi.fn(() => ({
    data: {
      providers: {
        copilot: { id: "copilot", name: "GitHub Copilot", settingsConfig: {} },
      },
      currentProviderId: "copilot",
    },
    isLoading: false,
    refetch: vi.fn(),
  })),
}));
vi.mock("@/lib/query", () => ({
  useProvidersQuery: mocks.providers,
}));
vi.mock("@/lib/api", () => ({
  providersApi: {
    onSwitched: vi.fn().mockResolvedValue(() => {}),
  },
  settingsApi: {
    getAvailableReleaseVersion: mocks.getAvailableReleaseVersion,
  },
}));
vi.mock("@/hooks/useProxyStatus", () => ({
  useProxyStatus: () => ({ isRunning: false, status: {} }),
}));
vi.mock("@/hooks/useSettings", () => ({
  useSettings: () => ({
    settings: { usageDashboardRefreshIntervalMs: 10000 },
    isLoading: false,
    autoSaveSettings: mocks.autoSaveSettings,
  }),
}));
vi.mock("@/components/providers/CopilotCard", () => ({
  CopilotCard: () => <div>GitHub Copilot</div>,
}));
vi.mock("@/components/overview/BridgeOverview", () => ({
  BridgeOverview: () => <div data-testid="bridge-overview">Overview</div>,
}));
vi.mock("@/components/overview/BridgeWarnings", () => ({
  BridgeWarnings: () => (
    <section data-testid="bridge-warnings">Warnings</section>
  ),
}));
vi.mock("@/components/proxy/ProxyToggle", () => ({
  ProxyToggle: () => (
    <button role="switch" aria-label="Proxy server" aria-checked={false} />
  ),
}));
vi.mock("@/components/settings/SettingsPage", () => ({
  SettingsPage: ({
    availableReleaseVersion,
    initialTab,
  }: {
    availableReleaseVersion?: string | null;
    initialTab?: string;
  }) => (
    <div
      data-testid="settings-page"
      data-initial-tab={initialTab}
      data-available-release={availableReleaseVersion ?? ""}
    >
      settings
    </div>
  ),
}));
vi.mock("@/components/usage/UsageDashboard", () => ({
  UsageDashboard: () => (
    <div data-testid="usage-dashboard">Usage dashboard</div>
  ),
}));
vi.mock("@/components/providers/CodexSetupSuggestion", () => ({
  CodexSetupSuggestion: () => (
    <div>
      read-only-suggestions
      <input aria-label="Codex TOML file" />
    </div>
  ),
}));
function renderApp() {
  const client = createTestQueryClient();
  const result = render(
    <QueryClientProvider client={client}>
      <App />
    </QueryClientProvider>,
  );
  return { ...result, client };
}
beforeEach(() => {
  mocks.getAvailableReleaseVersion.mockReset().mockResolvedValue(null);
});
afterEach(() => vi.unstubAllEnvs());
describe("Atlas application scope", () => {
  it("never checks for releases in a beta, even after returning to the app", async () => {
    vi.stubEnv("VITE_ATLAS_BETA_VERSION", "Beta-2026-1217-1327");
    mocks.getAvailableReleaseVersion.mockResolvedValue("9.0.0");
    const { client } = renderApp();
    fireEvent.click(screen.getByRole("button", { name: "Settings" }));
    await act(async () => {
      client.getQueryCache().onFocus();
      client.getQueryCache().onOnline();
      await client.invalidateQueries({ queryKey: ["available-release"] });
    });
    expect(mocks.getAvailableReleaseVersion).not.toHaveBeenCalled();
    expect(
      screen.queryByLabelText("1 update available"),
    ).not.toBeInTheDocument();
  });

  it("shows the update badge before Settings opens and keeps it across navigation", async () => {
    mocks.getAvailableReleaseVersion.mockResolvedValue("6.0.6");
    renderApp();
    const settings = await screen.findByRole("button", {
      name: "Settings 1 update available",
    });
    const badge = within(settings).getByLabelText("1 update available");
    expect(badge).toHaveTextContent("1");
    expect(badge).toHaveClass("bg-emerald-500/10");
    expect(screen.getByTestId("bridge-overview")).toBeVisible();
    fireEvent.click(settings);
    expect(screen.getByTestId("settings-page")).toHaveAttribute(
      "data-available-release",
      "6.0.6",
    );
    expect(badge).toHaveClass("bg-white", "text-blue-600");
    fireEvent.click(screen.getByRole("button", { name: "Overview" }));
    expect(badge).toBeVisible();
    expect(badge).toHaveClass("bg-emerald-500/10");
    expect(mocks.getAvailableReleaseVersion).toHaveBeenCalledOnce();
  });

  it("clears the badge and shared release result when a fresh check reports no update", async () => {
    mocks.getAvailableReleaseVersion.mockResolvedValue("6.0.6");
    const { client } = renderApp();
    fireEvent.click(
      await screen.findByRole("button", {
        name: "Settings 1 update available",
      }),
    );
    mocks.getAvailableReleaseVersion.mockResolvedValue(null);
    await act(async () => {
      await client.invalidateQueries({ queryKey: ["available-release"] });
    });
    await waitFor(() =>
      expect(
        screen.queryByLabelText("1 update available"),
      ).not.toBeInTheDocument(),
    );
    expect(screen.getByTestId("settings-page")).toHaveAttribute(
      "data-available-release",
      "",
    );
    expect(screen.getByRole("button", { name: "Settings" })).toBeVisible();
  });

  it("leaves navigation usable when the release check fails", async () => {
    mocks.getAvailableReleaseVersion.mockRejectedValue(new Error("offline"));
    renderApp();
    await waitFor(() =>
      expect(mocks.getAvailableReleaseVersion).toHaveBeenCalledOnce(),
    );
    expect(
      screen.queryByLabelText("1 update available"),
    ).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Settings" }));
    expect(screen.getByTestId("settings-page")).toBeVisible();
  });

  it("opens the Copilot overview", () => {
    renderApp();
    expect(screen.getByText("GitHub Copilot")).toBeVisible();
    expect(screen.getByRole("heading", { name: "Overview" })).toHaveClass(
      "sr-only",
    );
    expect(screen.getByTestId("bridge-overview")).toBeVisible();
    const warnings = screen.getByTestId("bridge-warnings");
    const provider = screen.getByText("GitHub Copilot");
    expect(warnings.parentElement).toBe(provider.parentElement);
    expect(
      warnings.compareDocumentPosition(provider) &
        Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
    expect(mocks.providers).toHaveBeenCalledWith();
    for (const title of [
      "skills.manage",
      "mcp.title",
      "prompts.manage",
      "sessionManager.title",
    ]) {
      expect(screen.queryByTitle(title)).not.toBeInTheDocument();
    }
  });
  it("keeps the navigation and proxy control visible while highlighting only the selected page", async () => {
    renderApp();
    const navigation = screen.getByRole("navigation", {
      name: "Main navigation",
    });
    const proxyControl = screen.getByRole("switch", { name: "Proxy server" });
    const selectedPage = () =>
      within(navigation).getByRole("button", { current: "page" });
    expect(
      within(navigation)
        .getAllByRole("button")
        .map((button) => button.textContent),
    ).toEqual(["Overview", "Usage", "Connect", "Settings"]);
    expect(selectedPage()).toHaveTextContent("Overview");
    expect(
      within(screen.getByRole("banner")).queryByRole("button", {
        name: "Health check",
      }),
    ).not.toBeInTheDocument();
    fireEvent.click(within(navigation).getByRole("button", { name: "Usage" }));
    expect(await screen.findByTestId("usage-dashboard")).toHaveTextContent(
      "Usage dashboard",
    );
    expect(selectedPage()).toHaveTextContent("Usage");
    expect(proxyControl).toBeVisible();
    expect(screen.queryByTestId("bridge-overview")).not.toBeInTheDocument();
    expect(screen.queryByTestId("settings-page")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Change refresh interval" }),
    ).not.toBeInTheDocument();
    fireEvent.click(
      within(navigation).getByRole("button", { name: "Settings" }),
    );
    expect(screen.getByTestId("settings-page")).toBeVisible();
    expect(selectedPage()).toHaveTextContent("Settings");
    expect(screen.getByRole("main")).toHaveClass("overflow-hidden");
    expect(screen.getByRole("main")).not.toHaveClass("overflow-y-auto");
    expect(proxyControl).toBeVisible();
    expect(screen.queryByTestId("usage-dashboard")).not.toBeInTheDocument();
    fireEvent.click(
      within(navigation).getByRole("button", { name: "Overview" }),
    );
    expect(screen.getByText("GitHub Copilot")).toBeVisible();
    expect(screen.getByTestId("bridge-overview")).toBeVisible();
    expect(selectedPage()).toHaveTextContent("Overview");
    expect(screen.getByRole("main")).toHaveClass("overflow-y-auto");
    expect(proxyControl).toBeVisible();
    expect(screen.queryByTestId("settings-page")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: /back/i }),
    ).not.toBeInTheDocument();
  });
  it("opens read-only connection previews through the persistent navigation", async () => {
    renderApp();
    const connect = screen.getByRole("button", { name: "Connect" });
    fireEvent.click(connect);
    expect(await screen.findByText("read-only-suggestions")).toBeVisible();
    expect(connect).toHaveAttribute("aria-current", "page");
    expect(screen.getByRole("button", { name: "Overview" })).toBeVisible();
    expect(screen.getByRole("switch", { name: "Proxy server" })).toBeVisible();
    expect(screen.queryByTestId("bridge-overview")).not.toBeInTheDocument();
  });
  it("retains keyboard navigation without leaving the connection page while editing a file path", () => {
    renderApp();
    fireEvent.keyDown(window, { key: ",", ctrlKey: true });
    expect(screen.getByTestId("settings-page")).toBeVisible();
    expect(screen.getByRole("button", { name: "Settings" })).toHaveAttribute(
      "aria-current",
      "page",
    );
    fireEvent.click(screen.getByRole("button", { name: "Connect" }));
    fireEvent.keyDown(
      screen.getByRole("textbox", { name: "Codex TOML file" }),
      {
        key: "Escape",
      },
    );
    expect(screen.getByText("read-only-suggestions")).toBeVisible();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.getByTestId("bridge-overview")).toBeVisible();
    expect(screen.getByRole("button", { name: "Overview" })).toHaveAttribute(
      "aria-current",
      "page",
    );
  });
});

it("opens Models from the numbered warning while retaining update notifications", async () => {
  mocks.mappingCount = 3;
  mocks.getAvailableReleaseVersion.mockResolvedValue("7.1.0");
  renderApp();
  expect(
    screen.getByLabelText("3 Claude mappings need attention"),
  ).toHaveTextContent("3");
  expect(await screen.findByLabelText("1 update available")).toBeVisible();
  fireEvent.click(
    screen.getByRole("button", {
      name: /Settings 3 Claude mappings need attention/,
    }),
  );
  expect(screen.getByTestId("settings-page")).toHaveAttribute(
    "data-initial-tab",
    "copilot",
  );
});
