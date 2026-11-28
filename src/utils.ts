// 工具函数 —— 5 段警示色、时间格式化与标准品牌样式

import type { CSSProperties } from "react";
import type { AccountCardModel, BrandStyle, QuotaUnit } from "./types";
import type { HealthStatus } from "./types";

/** 5 段用量等级（1-5）。hasCap=false 表示无上限（余额/成本型），返回 0 走品牌色。 */
export function usageLevel(pct: number | null, hasCap: boolean): number {
  if (!hasCap || pct === null) return 0;
  if (pct >= 100) return 5;
  if (pct >= 90) return 4;
  if (pct >= 80) return 3;
  if (pct >= 50) return 2;
  return 1;
}

export function levelClass(lv: number): string {
  return lv >= 1 && lv <= 5 ? `lv${lv}` : "brand";
}

export function queryScopeNotice(scope: AccountCardModel["query_scope"]): string | undefined {
  return scope === "credential" ? "凭证查询范围 · 账号和共享池未核实" : undefined;
}

/** 健康状态 → 状态点 class。AuthExpired/Exhausted 等映射到对应色。 */
export function statusDotClass(status: HealthStatus, maxLv: number): string {
  switch (status) {
    case "Unknown":
      return "neutral";
    case "AuthExpired":
    case "PermissionDenied":
    case "NetworkError":
      return "stale";
    case "Exhausted":
      return "lv5";
    case "Degraded":
      return "lv3";
    case "Ok":
    default:
      return maxLv >= 1 ? `lv${maxLv}` : "lv1";
  }
}

/** Unix 秒 → 精确到分钟的重置倒计时，按量级拼接 天/小时/分钟 */
export function resetIn(resetAt: number | null): string {
  if (!resetAt) return "";
  const secs = resetAt - Math.floor(Date.now() / 1000);
  if (secs <= 0) return "即将重置";
  const d = Math.floor(secs / 86400);
  const h = Math.floor((secs % 86400) / 3600);
  const m = Math.floor((secs % 3600) / 60);
  const parts: string[] = [];
  if (d > 0) parts.push(`${d} 天`);
  if (h > 0) parts.push(`${h} 小时`);
  if (m > 0) parts.push(`${m} 分钟`);
  return parts.length > 0 ? `${parts.join(" ")}后重置` : "即将重置";
}

/** Unix 秒 → "X 分钟前" */
export function updatedAgo(fetchedAt: number): string {
  const secs = Math.floor(Date.now() / 1000) - fetchedAt;
  if (secs < 60) return "刚刚";
  const m = Math.floor(secs / 60);
  if (m < 60) return `${m} 分钟前`;
  const h = Math.floor(m / 60);
  if (h < 24) return `${h} 小时前`;
  return `${Math.floor(h / 24)} 天前`;
}

/** 金额格式化：按币种符号 + 千分位 + 最多 2 位小数 */
export function fmtMoney(amount: number, currency: string): string {
  const sym = currency === "CNY" ? "¥" : currency === "USD" ? "$" : currency + " ";
  const v = amount.toLocaleString("en-US", { maximumFractionDigits: 2 });
  return `${sym}${v}`;
}

/** Token / 请求数紧凑显示：1.25K、8M、4.2B；原始值仍用于计算。 */
export function fmtTokens(n: number): string {
  if (!Number.isFinite(n)) return "—";
  const absolute = Math.abs(n);
  if (absolute < 1_000) return Math.round(n).toLocaleString("en-US");

  const units = [
    { threshold: 1_000_000_000_000, suffix: "T" },
    { threshold: 1_000_000_000, suffix: "B" },
    { threshold: 1_000_000, suffix: "M" },
    { threshold: 1_000, suffix: "K" },
  ];
  const unit = units.find(({ threshold }) => absolute >= threshold)!;
  const scaled = n / unit.threshold;
  const scaledAbsolute = Math.abs(scaled);
  const maximumFractionDigits = scaledAbsolute >= 100 ? 0 : scaledAbsolute >= 10 ? 1 : 2;
  return `${scaled.toLocaleString("en-US", { maximumFractionDigits })}${unit.suffix}`;
}

export function formatCredits(exact: string | undefined): string {
  if (!exact || !/^(0|[1-9]\d{0,20})(\.\d{1,18})?$/.test(exact)) return "—";
  const [whole, fraction = ""] = exact.split(".");
  const rounded = fraction.charAt(0) >= "5" ? (BigInt(whole) + 1n).toString() : whole;
  return `${rounded} 积分`;
}

export function expiryDate(expiresAt: number | undefined): string {
  if (expiresAt === undefined || !Number.isFinite(expiresAt)) return "";
  const date = new Date(expiresAt * 1000);
  if (Number.isNaN(date.getTime())) return "";
  return `到期 ${date.toLocaleDateString("zh-CN", {year: "numeric", month: "2-digit", day: "2-digit"})}`;
}

export function formatExactCurrency(
  exact: string, currency: string, compact: boolean | "small-orb" | "orb" = false,
): string {
  if (!/^(0|[1-9]\d{0,20})(\.\d{1,18})?$/.test(exact)) return "—";
  const [whole, fraction = ""] = exact.split(".");
  const symbol = currency === "USD" ? "$" : currency === "CNY" ? "¥" : currency + " ";
  const orb = compact === "orb" || compact === "small-orb";
  const small = compact === "small-orb";
  if (compact && whole.length > (orb ? 3 : 8)) {
    const group = Math.floor((whole.length - 1) / 3);
    const head = whole.length - 3 * group;
    const tail = whole.slice(head) + fraction;
    // Leave room for the sign, currency, and magnitude in the orb. With
    // three integer digits, a second decimal would hide the suffix.
    const decimals = small ? 3 - head : orb ? Math.min(2, 4 - head) : 2;
    const shown = tail.slice(0, decimals).replace(/0+$/, "");
    const approximate = /[1-9]/.test(tail.slice(decimals)) ? "≈" : "";
    return approximate + symbol + whole.slice(0, head) + (shown ? "." + shown : "")
      + ["", "K", "M", "B", "T", "P", "E"][group];
  }
  if (orb) {
    const decimals = small && whole.length === 3 ? 1 : 2;
    const shown = fraction.slice(0, decimals);
    if (/[1-9]/.test(fraction.slice(decimals))) {
      if (whole === "0" && shown === "00") return `<${symbol}0.01`;
      return `≈${symbol}${whole}.${shown}`;
    }
    return symbol + whole + (shown ? "." + shown : "");
  }
  const grouped = whole.replace(/\B(?=(\d{3})+(?!\d))/g, ",");
  if (compact === true && fraction.length > 4) {
    const shown = fraction.slice(0, 4).replace(/0+$/, "");
    const truncated = /[1-9]/.test(fraction.slice(4));
    if (whole === "0" && !shown && truncated) return `<${symbol}0.0001`;
    return `${truncated ? "≈" : ""}${symbol}${grouped}${shown ? "." + shown : ""}`;
  }
  return symbol + grouped + (fraction ? "." + fraction : "");
}

export function formatCardAmount(value: number | null, unit: QuotaUnit | null, exact?: string): string {
  if (unit === "Credits") return formatCredits(exact);
  if (unit && typeof unit === "object" && "Currency" in unit && exact !== undefined) {
    return formatExactCurrency(exact, unit.Currency, true);
  }
  if (value === null || unit === null) return "—";
  if (typeof unit === "object" && "Currency" in unit) return fmtMoney(value, unit.Currency);
  if (unit === "Tokens" || unit === "Requests") return fmtTokens(value);
  return `${Math.round(value)}%`;
}

/** 后端品牌配置 → 支持明暗模式的 CSS 变量；新供应商无需新增 CSS 选择器。 */
export function brandStyleVars(brand: BrandStyle): CSSProperties {
  return {
    "--brand-accent-light": brand.accent_light,
    "--brand-accent-alt-light": brand.accent_alt_light,
    "--brand-accent-dark": brand.accent_dark,
    "--brand-accent-alt-dark": brand.accent_alt_dark,
  } as CSSProperties;
}
