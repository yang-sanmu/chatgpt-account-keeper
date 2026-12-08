import { beforeEach, describe, expect, it, vi } from "vitest";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { AccountDeleteDialog } from "../account-delete-dialog";
import { __resetKeeperStoreForTests, useKeeperStore } from "@/store/keeperStore";
import { makeAccount, tauri } from "@/test/harness";

beforeEach(() => {
  vi.clearAllMocks();
  tauri.reset();
  __resetKeeperStoreForTests();
});

describe("account lifecycle choices", () => {
  it("defaults to disabling the account while retaining its Profile", async () => {
    const user = userEvent.setup();
    tauri.onMethod("accounts.update", (params) =>
      makeAccount({ id: String(params.id), enabled: false }),
    );
    render(
      <AccountDeleteDialog
        open
        onOpenChange={vi.fn()}
        accounts={[{ id: "acc-1", name: "user@example.com" }]}
      />,
    );

    await user.click(screen.getByRole("button", { name: "停用并保留" }));

    await waitFor(() => {
      const call = tauri.calls.find((item) => item.command === "core_update_account");
      expect(call?.args).toEqual({ id: "acc-1", patch: { enabled: false } });
    });
    expect(tauri.methodSequence()).not.toContain("accounts.remove");
  });

  it("permanent deletion always purges the account Profile", async () => {
    const user = userEvent.setup();
    tauri.onMethod("accounts.remove", () => ({ ok: true }));
    const removeSpy = vi.spyOn(useKeeperStore.getState(), "removeAccount");
    render(
      <AccountDeleteDialog
        open
        onOpenChange={vi.fn()}
        accounts={[{ id: "acc-1", name: "user@example.com" }]}
      />,
    );

    await user.click(screen.getByRole("radio", { name: /永久删除账号和 Profile/ }));
    await user.click(screen.getByRole("button", { name: "永久删除" }));

    await waitFor(() => {
      expect(removeSpy).toHaveBeenCalledWith("acc-1", "purge");
      const call = tauri.calls.find((item) => item.command === "core_remove_account");
      expect(call?.args).toEqual({ input: { id: "acc-1", profileAction: "purge" } });
    });
  });
});
