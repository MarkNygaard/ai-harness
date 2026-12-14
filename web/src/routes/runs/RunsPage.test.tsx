import { afterEach, describe, expect, it, vi } from "vitest";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { RunRow } from "./RunsPage";
import type { RunStatus, RunSummary } from "@/types/run";

function summary(status: RunStatus): RunSummary {
  return {
    id: "run-1",
    workflow_name: "task",
    title: "Fix the thing",
    description: null,
    status,
    project: null,
    node_count: 4,
    recorded_at: new Date().toISOString(),
    started_at: null,
    ended_at: null,
    ab_pair_id: null,
    ab_arm: null,
    ab_label: null,
    trigger_source: "ui",
    trigger_actor: null,
    triggered_by: null,
  };
}

/** Record every request with a method, and answer each with an empty 204. */
function serve() {
  const posted: string[] = [];
  global.fetch = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    if (init?.method) posted.push(`${init.method} ${String(input)}`);
    return new Response(null, { status: 204 });
  }) as unknown as typeof fetch;
  return posted;
}

function mount(status: RunStatus) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={["/runs"]}>
        <Routes>
          <Route path="/runs" element={<RunRow run={summary(status)} />} />
          <Route path="/runs/:id" element={<p>run page</p>} />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

describe("<RunRow>", () => {
  const originalFetch = global.fetch;

  afterEach(() => {
    global.fetch = originalFetch;
    vi.restoreAllMocks();
  });

  it("takes a queued run out of the queue without opening it", async () => {
    const posted = serve();
    mount("queued");

    await userEvent.click(
      screen.getByRole("button", { name: "Remove from queue" }),
    );

    await waitFor(() =>
      expect(posted).toContain("POST /api/runs/run-1/cancel"),
    );
    // The row is a link; the click must not have followed it.
    expect(screen.queryByText("run page")).toBeNull();
  });

  it.each<RunStatus>(["running", "completed", "failed", "cancelled"])(
    "offers no queue removal for a %s run",
    (status) => {
      serve();
      mount(status);
      expect(
        screen.queryByRole("button", { name: "Remove from queue" }),
      ).toBeNull();
    },
  );
});
