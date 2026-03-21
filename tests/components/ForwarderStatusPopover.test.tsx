import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import ForwarderStatusPopover from "@/components/forwarder/ForwarderStatusPopover";

const invokeMock = vi.fn();
const toastSuccessMock = vi.fn();
const toastErrorMock = vi.fn();
const clipboardWriteMock = vi.fn();

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

vi.mock("sonner", () => ({
  toast: {
    success: (...args: unknown[]) => toastSuccessMock(...args),
    error: (...args: unknown[]) => toastErrorMock(...args),
  },
}));

function renderWithQueryClient() {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });

  return render(
    <QueryClientProvider client={queryClient}>
      <ForwarderStatusPopover />
    </QueryClientProvider>,
  );
}

describe("ForwarderStatusPopover", () => {
  beforeEach(() => {
    invokeMock.mockReset();
    toastSuccessMock.mockReset();
    toastErrorMock.mockReset();
    clipboardWriteMock.mockReset();

    Object.defineProperty(navigator, "clipboard", {
      value: { writeText: clipboardWriteMock },
      configurable: true,
    });

    invokeMock.mockImplementation((command: string) => {
      if (command === "get_forwarder_status") {
        return Promise.resolve({
          running: true,
          routeCount: 1,
          routes: [
            {
              appType: "codex",
              providerId: "provider-a",
              localPort: 56101,
              localUrl: "http://localhost:56101",
              upstreamBaseUrl: "https://semantic.invalid:8443",
              connectionOverride: "1.2.3.4:12345",
              chain: "http://localhost:56101 -> https://semantic.invalid:8443",
            },
          ],
        });
      }

      if (command === "refresh_forwarder_routes") {
        return Promise.resolve({
          running: true,
          routeCount: 1,
          routes: [
            {
              appType: "codex",
              providerId: "provider-a",
              localPort: 56101,
              localUrl: "http://localhost:56101",
              upstreamBaseUrl: "https://semantic.invalid:8443",
              connectionOverride: "1.2.3.4:12345",
              chain: "http://localhost:56101 -> https://semantic.invalid:8443",
            },
          ],
        });
      }

      return Promise.resolve(null);
    });
  });

  it("shows running routes and supports refresh/copy actions", async () => {
    renderWithQueryClient();

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("get_forwarder_status");
    });

    fireEvent.click(screen.getByTitle("本地转发器"));

    expect(
      await screen.findByText(
        "http://localhost:56101 -> https://semantic.invalid:8443",
      ),
    ).toBeInTheDocument();

    fireEvent.click(screen.getByTitle("复制此链路"));
    await waitFor(() => {
      expect(clipboardWriteMock).toHaveBeenCalledWith(
        "http://localhost:56101 -> https://semantic.invalid:8443",
      );
    });

    fireEvent.click(screen.getByTitle("重建链路"));
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("refresh_forwarder_routes");
    });
  });
});
