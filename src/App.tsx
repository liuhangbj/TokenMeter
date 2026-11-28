// 托盘下拉面板主组件
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { AccountCardModel, AppSettings as Settings } from "./types";
import { ProviderCard } from "./ProviderCard";
import { SettingsPanel } from "./SettingsPanel";
import { AddProvider, BrowserPollFlow } from "./AddProvider";
import {
  currentUpdateState,
  installAndRelaunch,
  startUpdateMonitoring,
  subscribeUpdate,
  type UpdateState,
} from "./updater";
import { UpdateNotice } from "./UpdateNotice";
import { QaFixtureLabel } from "./QaFixtureLabel";
import { IconSettings, IconSort, IconCheck, IconRefresh, IconGauge } from "./icons";
import {
  applyTheme, readStoredAppearance, readStoredTheme, subscribeSystemAppearance,
} from "./themeRuntime";

/** 与后端 PANEL_W / PANEL_H 保持一致。 */
const PANEL_MAX_HEIGHT = 800;
const IS_WINDOWS = navigator.userAgent.includes("Windows");

// WebView2 使用不透明宿主窗口；CSS 需要知道平台以避免透明圆角等 macOS 专属效果。
document.documentElement.dataset.platform = IS_WINDOWS ? "windows" : "macos";

export function resolveAccountName(
  accountId: string,
  returnedLabel: string | null | undefined,
  nicknames: Record<string, string> | null | undefined,
): string {
  return nicknames?.[accountId]?.trim() || returnedLabel?.trim() || accountId;
}

export function withAccountNickname(settings: Settings, accountId: string, draft: string): Settings {
  const account_nicknames = { ...(settings.account_nicknames ?? {}) };
  const nickname = draft.trim();
  if (nickname) account_nicknames[accountId] = nickname;
  else delete account_nicknames[accountId];
  return { ...settings, account_nicknames };
}

function withoutAccountReferences(settings: Settings, accountId: string): Settings {
  const account_nicknames = { ...(settings.account_nicknames ?? {}) };
  delete account_nicknames[accountId];
  return {
    ...settings,
    card_order: (settings.card_order ?? []).filter((id) => id !== accountId),
    account_nicknames,
    floating_orb: {
      ...settings.floating_orb,
      active_account_id: settings.floating_orb.active_account_id === accountId
        ? null
        : settings.floating_orb.active_account_id,
    },
  };
}

/** 按"紧张度"降序排序（默认）。无窗口的按余额可用性排后。 */
function sortByUrgency(cards: AccountCardModel[]): AccountCardModel[] {
  return [...cards].sort((a, b) => urgency(b) - urgency(a));
}

function urgency(card: AccountCardModel): number {
  const used = card.primary.health_used_percent ?? 0;
  if (used > 0) return used;
  if (card.status === "Exhausted") return 100;
  if (card.primary.value !== null || card.primary.exact_decimal) return 1;
  return 0;
}

/** 按用户自定义顺序排序；未在顺序表里的追加到末尾（保持原相对序）。 */
function applyCustomOrder(cards: AccountCardModel[], order: string[]): AccountCardModel[] {
  if (order.length === 0) return cards;
  const idx = new Map(order.map((id, i) => [id, i]));
  return [...cards].sort((a, b) => {
    const ia = idx.has(a.account_id) ? idx.get(a.account_id)! : order.length;
    const ib = idx.has(b.account_id) ? idx.get(b.account_id)! : order.length;
    return ia - ib;
  });
}

export default function App() {
  const panelRef = useRef<HTMLDivElement>(null);
  const fixedRef = useRef<HTMLDivElement>(null);
  const contentRef = useRef<HTMLDivElement>(null);
  const lastPanelHeight = useRef<number | null>(null);
  const [cards, setCards] = useState<AccountCardModel[]>([]);
  const [settings, setSettings] = useState<Settings | null>(null);
  const [customOrder, setCustomOrder] = useState<string[]>([]);
  const [loading, setLoading] = useState(true);
  const [spinning, setSpinning] = useState(false);
  const [showSettings, setShowSettings] = useState(false);
  const [editMode, setEditMode] = useState(false);
  const [renamingAccountId, setRenamingAccountId] = useState<string | null>(null);
  const [removingAccountId, setRemovingAccountId] = useState<string | null>(null);
  const [removeBusyAccountId, setRemoveBusyAccountId] = useState<string | null>(null);
  const [nicknameDraft, setNicknameDraft] = useState("");
  const nicknameInputRef = useRef<HTMLInputElement>(null);
  const [configured, setConfigured] = useState(false); // 是否已配置过 provider
  const [gotUpdate, setGotUpdate] = useState(false);    // 是否收到过一次刷新完成事件
  const [view, setView] = useState<"home" | "add">("home"); // 内嵌视图：主面板 / 添加供应商
  const [reauth, setReauth] = useState<AccountCardModel | null>(null);
  const loadEpoch = useRef(0);
  const [updateState, setUpdateState] = useState<UpdateState>(currentUpdateState());

  // 固定区（标题 + 设置）不参与滚动；内容区独立滚动。窗口按两区自然高度
  // 自适应收缩，超过 800px 时只压缩内容区。Windows 也走相同测量逻辑；
  // 其位置稳定由原生层的右下角锚点负责，不能再用固定高度掩盖定位问题。
  useLayoutEffect(() => {
    const panel = panelRef.current;
    const content = contentRef.current;
    if (!panel || !content) return;

    let frame: number | null = null;
    const resize = () => {
      frame = null;
      const style = window.getComputedStyle(panel);
      const borders =
        Number.parseFloat(style.borderTopWidth) + Number.parseFloat(style.borderBottomWidth);
      const paddings =
        Number.parseFloat(style.paddingTop) + Number.parseFloat(style.paddingBottom);
      const fixedHeight = fixedRef.current?.getBoundingClientRect().height ?? 0;
      const contentHeight = content.scrollHeight;
      const height = Math.min(
        PANEL_MAX_HEIGHT,
        Math.ceil(fixedHeight + contentHeight + paddings + borders),
      );

      if (lastPanelHeight.current === height) return;
      lastPanelHeight.current = height;
      // 由原生层同时更新尺寸与锚点。单独调用 WebView setSize 会让 macOS
      // 在某些高度变化中重新安置无边框窗口，导致右上角面板跳回屏幕中央。
      invoke("resize_panel", { height })
        .catch((error) => console.error("调整面板尺寸失败", error));
    };
    const scheduleResize = () => {
      if (frame !== null) window.cancelAnimationFrame(frame);
      frame = window.requestAnimationFrame(resize);
    };

    const observer = new ResizeObserver(scheduleResize);
    observer.observe(panel);
    observer.observe(content);
    if (fixedRef.current) observer.observe(fixedRef.current);
    scheduleResize();

    return () => {
      observer.disconnect();
      if (frame !== null) window.cancelAnimationFrame(frame);
    };
  }, [view, showSettings]);

  // 加载设置（拿 card_order）
  useEffect(() => {
    invoke<Settings>("get_settings")
      .then((s) => {
        const theme = s.theme ?? "classic";
        const appearance = s.appearance ?? "system";
        applyTheme(theme, appearance);
        setSettings({ ...s, theme, appearance });
        setCustomOrder(s.card_order ?? []);
      })
      .catch(console.error);
  }, []);

  useEffect(() => {
    const unlisten = listen<string>("focus-account-card", ({ payload: accountId }) => {
      setView("home");
      setShowSettings(false);
      setEditMode(false);
      window.setTimeout(() => {
        const target = Array.from(document.querySelectorAll<HTMLElement>("[data-account-id]"))
          .find((element) => element.dataset.accountId === accountId);
        target?.scrollIntoView({ behavior: "smooth", block: "center" });
        target?.classList.add("focus-pulse");
        window.setTimeout(() => target?.classList.remove("focus-pulse"), 1400);
      }, 80);
    });
    return () => { unlisten.then((dispose) => dispose()); };
  }, []);

  useEffect(() => subscribeSystemAppearance(() => {
    const appearance = readStoredAppearance();
    if (appearance !== "system") return;
    applyTheme(readStoredTheme(), appearance);
  }), []);

  useEffect(() => {
    const unlisten = listen<Settings>("settings-updated", ({ payload }) => {
      setSettings(payload);
      setCustomOrder(payload.card_order ?? []);
    });
    return () => { unlisten.then((dispose) => dispose()); };
  }, []);

  const load = useCallback(async () => {
    const epoch = ++loadEpoch.current;
    try {
      const data = await invoke<AccountCardModel[]>("get_account_cards");
      if (loadEpoch.current !== epoch) return;
      setCards(data);
      if (data.length === 0) {
        // 首屏防闪烁：启动时快照还没抓完，先确认是否已有配置，
        // 避免把"正在获取"误显示成"还没有添加供应商"。
        const has = await invoke<boolean>("has_configured_providers").catch(() => false);
        if (loadEpoch.current === epoch) setConfigured(has);
      }
    } catch (e) {
      console.error("get_account_cards 失败", e);
    } finally {
      if (loadEpoch.current === epoch) {
        setLoading(false);
        setSpinning(false);
      }
    }
  }, []);

  useEffect(() => {
    invoke("on_panel_open").catch(console.error);
    load();
  }, [load]);

  // 检查与下载在后台完成；安装和重启必须由用户点击确认。
  useEffect(() => subscribeUpdate(setUpdateState), []);
  useEffect(() => startUpdateMonitoring(), []);

  useEffect(() => {
    const onVisible = () => {
      if (document.visibilityState === "visible") {
        invoke("on_panel_open").catch(console.error);
        setTimeout(load, 800);
      }
    };
    document.addEventListener("visibilitychange", onVisible);
    window.addEventListener("focus", onVisible);
    const unlisten = listen("snapshots-updated", () => {
      setGotUpdate(true);
      load();
    });
    return () => {
      document.removeEventListener("visibilitychange", onVisible);
      window.removeEventListener("focus", onVisible);
      unlisten.then((f) => f());
    };
  }, [load]);

  // 调试钩子：后端 TOKENMETER_AUTO_PANEL=1 启动时自动进入"添加供应商"视图。
  // 事件（push）可能早于前端监听注册而丢失，因此挂载时再主动拉取（pull）一次。
  useEffect(() => {
    invoke<boolean>("debug_auto_panel")
      .then((auto) => {
        if (auto) setView("add");
      })
      .catch(() => {});
    const un = listen("debug-auto-panel", () => setView("add"));
    return () => {
      un.then((f) => f());
    };
  }, []);

  const onRefresh = () => {
    setSpinning(true);
    invoke("on_panel_open").catch(console.error);
    setTimeout(load, 800);
  };

  const onAdd = () => {
    setReauth(null);
    setView("add");
  };
  const closeAuth = () => {
    setReauth(null);
    setView("home");
    void load();
  };

  const defaultAccountName = (accountId: string) => {
    const returned = cards.find((card) => card.account_id === accountId)?.account_label;
    return resolveAccountName(accountId, returned, null);
  };

  /** 显示优先级：自定义别名 → 平台选出的用户名/邮箱/ID → 本地账号主键。 */
  const accountName = (accountId: string) => {
    const returned = cards.find((card) => card.account_id === accountId)?.account_label;
    return resolveAccountName(accountId, returned, settings?.account_nicknames);
  };

  const onRemove = async (accountId: string) => {
    setRemoveBusyAccountId(accountId);
    try {
      await invoke("remove_provider", { accountId });
      ++loadEpoch.current;
      setCards((current) => current.filter((card) => card.account_id !== accountId));
      setCustomOrder((current) => current.filter((id) => id !== accountId));
      setSettings((current) => current ? withoutAccountReferences(current, accountId) : current);
      setRemovingAccountId(null);
      await load();
    } catch (e) {
      console.error("移除供应商失败", e);
    } finally {
      setRemoveBusyAccountId(null);
    }
  };

  const beginRename = (accountId: string) => {
    setRemovingAccountId(null);
    setNicknameDraft(settings?.account_nicknames?.[accountId] ?? "");
    setRenamingAccountId(accountId);
  };

  const beginRemove = (accountId: string) => {
    setRenamingAccountId(null);
    setRemovingAccountId(accountId);
  };

  useEffect(() => {
    if (!renamingAccountId) return;
    const frame = window.requestAnimationFrame(() => {
      nicknameInputRef.current?.focus();
      nicknameInputRef.current?.select();
    });
    return () => window.cancelAnimationFrame(frame);
  }, [renamingAccountId]);

  const saveNickname = async (accountId: string) => {
    const previous = settings;
    if (previous) setSettings(withAccountNickname(previous, accountId, nicknameDraft));
    setRenamingAccountId(null);
    try {
      const saved = await invoke<Settings>("set_account_nickname", {
        accountId,
        nickname: nicknameDraft,
      });
      setSettings(saved);
    } catch (e) {
      console.error("保存账号昵称失败", e);
      setSettings(previous);
      setRenamingAccountId(accountId);
    }
  };

  // ---- 上下箭头排序（比拖拽更可靠，菜单栏小面板拖拽易被拦截）----
  const persistOrder = async (order: string[]) => {
    const previous = settings;
    if (previous) setSettings({ ...previous, card_order: order });
    try {
      const saved = await invoke<Settings>("set_card_order", { cardOrder: order });
      setSettings(saved);
    } catch (e) {
      console.error("保存排序失败", e);
      setSettings(previous);
      setCustomOrder(previous?.card_order ?? []);
    }
  };

  /** 把账号实例在 displayed 里上移/下移一位。 */
  const move = (id: string, dir: -1 | 1) => {
    const current = displayed.map((s) => s.account_id);
    const idx = current.indexOf(id);
    const target = idx + dir;
    if (idx < 0 || target < 0 || target >= current.length) return;
    const next = [...current];
    [next[idx], next[target]] = [next[target], next[idx]];
    setCustomOrder(next);
    persistOrder(next);
  };

  // 显示顺序：有自定义顺序用自定义，否则按紧张度
  const displayed = customOrder.length > 0 ? applyCustomOrder(cards, customOrder) : sortByUrgency(cards);

  return (
    <div ref={panelRef} className="popover">
      {view === "add" ? (
        <div className="popover-scroll popover-scroll-add">
          <div ref={contentRef} className="popover-content">
            <QaFixtureLabel />
            {reauth ? (
              <BrowserPollFlow
                key={reauth.account_id}
                providerId={reauth.provider.id}
                accountId={reauth.account_id}
                hint="请使用此槽位原来的账号与团队登录。"
                onBack={closeAuth}
                onDone={closeAuth}
              />
            ) : <AddProvider onDone={closeAuth} />}
          </div>
        </div>
      ) : (
        <div className="popover-body">
          <div ref={fixedRef} className="popover-fixed">
            <QaFixtureLabel />
            <div className="popover-head">
              <span className="popover-mark"><IconGauge /></span>
              <span className="popover-title">TokenMeter</span>
              <span className="spacer" />
              {cards.length > 0 && (
                <button
                  className={`icon-btn ${editMode ? "active" : ""}`}
                  onClick={() => {
                    setEditMode((v) => !v);
                    setRenamingAccountId(null);
                    setRemovingAccountId(null);
                  }}
                  title={editMode ? "完成编辑" : "编辑账号"}
                >
                  {editMode ? <IconCheck /> : <IconSort />}
                </button>
              )}
              <button className="icon-btn" onClick={() => setShowSettings((v) => !v)} title="设置">
                <IconSettings />
              </button>
              <button className="icon-btn" onClick={onRefresh} title="刷新">
                <span className={spinning ? "spin" : ""} style={{ display: "inline-flex" }}>
                  <IconRefresh />
                </span>
              </button>
            </div>

            <UpdateNotice
              state={updateState}
              onInstall={() => void installAndRelaunch()}
            />

            {showSettings && <SettingsPanel />}
          </div>

          <div className="popover-scroll">
            <div ref={contentRef} className="popover-content">

            {loading ? (
            <div className="empty">加载中…</div>
          ) : cards.length === 0 ? (
            <div className="empty">
              {configured && !gotUpdate ? (
                "正在获取额度数据…"
              ) : (
                <>
                  还没有添加供应商
                  <br />
                  点击下方按钮开始
                </>
              )}
            </div>
          ) : (
            displayed.map((s, i) => (
              <div
                key={s.account_id}
                data-account-id={s.account_id}
                className={`card-drag-wrap ${editMode ? "editable" : ""} ${renamingAccountId === s.account_id ? "renaming" : ""} ${removingAccountId === s.account_id ? "removing" : ""}`}
              >
                {editMode && renamingAccountId === s.account_id && (
                  <form
                    className="nickname-editor"
                    onSubmit={(event) => {
                      event.preventDefault();
                      saveNickname(s.account_id);
                    }}
                  >
                    <input
                      ref={nicknameInputRef}
                      value={nicknameDraft}
                      onChange={(event) => setNicknameDraft(event.target.value)}
                      onKeyDown={(event) => {
                        if (event.key === "Escape") setRenamingAccountId(null);
                      }}
                      placeholder={`默认：${defaultAccountName(s.account_id)}`}
                      aria-label="账号别名"
                    />
                    <button className="sort-btn save" type="submit" title="保存别名">✓</button>
                    <button
                      className="sort-btn"
                      type="button"
                      onClick={() => setRenamingAccountId(null)}
                      title="取消"
                    >
                      ×
                    </button>
                  </form>
                )}
                {editMode && removingAccountId === s.account_id && (
                  <div className="remove-confirm" role="alert">
                    <span className="remove-confirm-label" title={`${s.provider.name} · ${accountName(s.account_id)}`}>
                      删除 {s.provider.name}？
                    </span>
                    <button
                      className="remove-confirm-btn danger"
                      type="button"
                      disabled={removeBusyAccountId === s.account_id}
                      onClick={() => onRemove(s.account_id)}
                    >
                      {removeBusyAccountId === s.account_id ? "删除中…" : "确认删除"}
                    </button>
                    <button
                      className="remove-confirm-btn"
                      type="button"
                      disabled={removeBusyAccountId === s.account_id}
                      onClick={() => setRemovingAccountId(null)}
                    >
                      取消
                    </button>
                  </div>
                )}
                {editMode
                  && renamingAccountId !== s.account_id
                  && removingAccountId !== s.account_id && (
                  <div className="sort-arrows">
                    {s.can_reauthorize && (
                      <button
                        className="sort-btn"
                        type="button"
                        title="重新授权"
                        onClick={() => {
                          setReauth(s);
                          setView("add");
                        }}
                      >
                        ⟳
                      </button>
                    )}
                    <button
                      className="sort-btn"
                      type="button"
                      onClick={() => beginRename(s.account_id)}
                      title="设置账号昵称"
                    >
                      ✎
                    </button>
                    <button
                      className="sort-btn"
                      type="button"
                      disabled={i === 0}
                      onClick={() => move(s.account_id, -1)}
                      title="上移"
                    >
                      ↑
                    </button>
                    <button
                      className="sort-btn"
                      type="button"
                      disabled={i === displayed.length - 1}
                      onClick={() => move(s.account_id, 1)}
                      title="下移"
                    >
                      ↓
                    </button>
                    <button
                      className="sort-btn danger"
                      type="button"
                      onClick={() => beginRemove(s.account_id)}
                      title="移除供应商"
                    >
                      ✕
                    </button>
                  </div>
                )}
                <ProviderCard card={s} accountLabel={accountName(s.account_id)} />
              </div>
            ))
          )}

              <div className="popover-foot">
                <button className="btn primary" onClick={onAdd}>
                  + 添加供应商
                </button>
              </div>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
