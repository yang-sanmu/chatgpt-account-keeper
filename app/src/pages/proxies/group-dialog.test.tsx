import { beforeEach, describe, expect, it, vi } from "vitest";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { GroupDialog } from "./group-dialog";
import { __resetKeeperStoreForTests } from "@/store/keeperStore";
import { tauri } from "@/test/harness";

beforeEach(() => {
  vi.clearAllMocks();
  tauri.reset();
  __resetKeeperStoreForTests();
});

describe("GroupDialog [F9] 编辑分组时区/语言增量提交", () => {
  it("仅修改名称时不回传未改动的自动探测 timezone/locale", async () => {
    const user = userEvent.setup();
    const received: Record<string, unknown>[] = [];
    tauri.onMethod("groups.update", (params) => {
      received.push(params);
      return {
        id: "grp-1",
        name: "日本节点（改名）",
        proxyId: null,
        timezone: "Asia/Tokyo",
        locale: "ja-JP",
      };
    });

    const onClose = vi.fn();
    render(
      <GroupDialog
        state={{
          mode: "edit",
          group: {
            id: "grp-1",
            name: "日本节点",
            proxyId: null,
            timezone: "Asia/Tokyo",
            locale: "ja-JP",
          },
        }}
        onClose={onClose}
      />,
    );

    const nameInput = screen.getByLabelText("分组名称");
    await user.clear(nameInput);
    await user.type(nameInput, "日本节点（改名）");
    await user.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() => expect(received).toHaveLength(1));
    expect(received[0]).toEqual({
      id: "grp-1",
      patch: {
        name: "日本节点（改名）",
        proxyId: null,
      },
    });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("显式清空时区时回传 timezone: null 以恢复自动探测", async () => {
    const user = userEvent.setup();
    const received: Record<string, unknown>[] = [];
    tauri.onMethod("groups.update", (params) => {
      received.push(params);
      return {
        id: "grp-1",
        name: "日本节点",
        proxyId: null,
        timezone: null,
        locale: "ja-JP",
      };
    });

    const onClose = vi.fn();
    render(
      <GroupDialog
        state={{
          mode: "edit",
          group: {
            id: "grp-1",
            name: "日本节点",
            proxyId: null,
            timezone: "Asia/Tokyo",
            locale: "ja-JP",
          },
        }}
        onClose={onClose}
      />,
    );

    const tzInput = screen.getByLabelText("时区");
    await user.clear(tzInput);
    await user.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() => expect(received).toHaveLength(1));
    expect(received[0]).toEqual({
      id: "grp-1",
      patch: {
        name: "日本节点",
        proxyId: null,
        timezone: null,
      },
    });
  });
});
