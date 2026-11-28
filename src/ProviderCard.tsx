// 标准账户卡片：只识别主指标、额度行与余额行，不感知具体供应商。
import type { AccountCardModel, BalanceCardItem, QuotaCardItem, QuotaUnit } from "./types";
import {
  brandStyleVars, expiryDate, formatCardAmount, formatExactCurrency, levelClass, queryScopeNotice, resetIn, statusDotClass,
  updatedAgo, usageLevel,
} from "./utils";
import { BrandIcon } from "./icons";
import { openExternal } from "./external";

function Amount({ value, unit, exact }: { value: number | null; unit: QuotaUnit | null; exact?: string }) {
  const display = formatCardAmount(value, unit, exact);
  if (unit === "Credits" && display !== "—") {
    const [digits] = display.split(" ");
    return <span className="credit-amount" title={display}>{digits} <span>积分</span></span>;
  }
  const currency = unit && typeof unit === "object" && "Currency" in unit ? unit.Currency : null;
  const full = exact && currency ? formatExactCurrency(exact, currency) : null;
  if (!full || display === "—" || display === full) return <>{display}</>;
  return (
    <details className="exact-value">
      <summary aria-label={`${display}，查看完整金额`} title={full}>{display}</summary>
      <span className="exact-value-text">{full}</span>
    </details>
  );
}

/** 各平台返回精度不一致；额度百分比统一四舍五入为整数展示。 */
function formatPercent(value: number): string {
  return `${Math.round(value)}%`;
}

function quotaUsageText(item: QuotaCardItem): string {
  const pct = item.used_percent;
  if (item.unit === "Percent") return pct === null ? "—" : formatPercent(pct);
  const hasBothCounts = item.limit !== null && item.used !== null;
  const hasPartialCount = pct === null && (item.limit !== null || item.used !== null);
  if (hasBothCounts || hasPartialCount) {
    const amount = `${formatCardAmount(item.used, item.unit)} / ${formatCardAmount(item.limit, item.unit)}`;
    return pct === null ? amount : `${amount} · ${formatPercent(pct)}`;
  }
  if (item.used !== null) return formatCardAmount(item.used, item.unit);
  if (pct !== null) return formatPercent(pct);
  return "—";
}

function QuotaRow({ item }: { item: QuotaCardItem }) {
  const hasCap = item.limit !== null && item.limit > 0;
  const level = usageLevel(item.used_percent, hasCap);
  const cls = hasCap ? levelClass(level) : "brand";

  return (
    <div className="wrow quota-row">
      <div className="wrow-top">
        <span className="wrow-label">{item.label}</span>
        <span className="wrow-reset">{resetIn(item.reset_at)}</span>
        <span className="wrow-pct tnum">{quotaUsageText(item)}</span>
      </div>
      <div className="bar">
        {item.used_percent !== null && <i className={cls} style={{ width: `${Math.min(100, Math.max(0, item.used_percent))}%` }} />}
      </div>
    </div>
  );
}

function BalanceRow({ item }: { item: BalanceCardItem }) {
  const expiry = expiryDate(item.expires_at);
  return (
    <div className="wrow metric-row">
      <div className="wrow-top">
        <span className="wrow-label">{item.label}</span>
        <span className="wrow-reset" title={expiry && item.expires_at !== undefined
          ? new Date(item.expires_at * 1000).toLocaleString("zh-CN") : undefined}>{expiry}</span>
        <span className="wrow-pct tnum">
          <Amount value={item.value} unit={item.unit} exact={item.exact_decimal} />
        </span>
      </div>
    </div>
  );
}

function planTierClass(tier: number | null): string {
  if (tier === 0) return "tier-free";
  return tier !== null && tier >= 1 && tier <= 5 ? `tier-${tier}` : "tier-neutral";
}

export function ProviderCard({
  card,
  accountLabel,
}: {
  card: AccountCardModel;
  accountLabel?: string;
}) {
  const healthLevel = card.primary.health_used_percent === null
    ? 0
    : usageLevel(card.primary.health_used_percent, true);
  const dotCls = statusDotClass(card.status, healthLevel);
  const quotaItems = card.items.filter((item): item is QuotaCardItem => item.kind === "quota");
  const balanceItems = card.items.filter((item): item is BalanceCardItem => item.kind === "balance");
  const link = card.provider.detail_url;
  const notice = queryScopeNotice(card.query_scope);

  return (
    <div
      className="card"
      data-brand={card.provider.brand.key}
      style={brandStyleVars(card.provider.brand)}
    >
      <div className="card-head">
        <span className="brand-icon">
          <BrandIcon brand={card.provider.brand.key} label={card.provider.name} />
        </span>
        <span className="card-identity">
          <span className="card-name">{card.provider.name}</span>
          {accountLabel && <span className="account-label" title={accountLabel}>{accountLabel}</span>}
        </span>
        <span className="spacer" />
        {card.plan && (
          <span className={`plan-badge ${planTierClass(card.plan.tier)}`}>{card.plan.name}</span>
        )}
        <span className={`status-dot ${dotCls}`} title="用量状态" />
      </div>

      {notice && <div className="card-query-scope">{notice}</div>}
      <div className="balance-meta">
        <span className="balance-sub">{card.primary.label}</span>
        <span className="updated-at">{card.fetched_at > 0 ? `更新于 ${updatedAgo(card.fetched_at)}` : "尚无观测"}</span>
      </div>
      <div className="balance-hero tnum"><Amount value={card.primary.value} unit={card.primary.unit} exact={card.primary.exact_decimal} /></div>

      {/* 映射层已决定语义；UI 永远按“全部额度 → 全部余额”排列。 */}
      <div className="card-details">
        {quotaItems.map((item, index) => <QuotaRow key={`quota-${index}-${item.label}`} item={item} />)}
        {balanceItems.map((item, index) => <BalanceRow key={`balance-${index}-${item.label}`} item={item} />)}
      </div>

      <div className="card-foot">
        {card.status === "NetworkError" && card.last_error && (
          <span className="foot-error" title={card.last_error}>
            {card.primary.value !== null || card.primary.exact_decimal || card.items.length
              ? "刷新失败 · 显示上次数据" : "刷新失败"}
          </span>
        )}
        {card.status === "Degraded" && card.last_error && (
          <span className="foot-error" title={card.last_error}>部分数据暂不可用</span>
        )}
        {card.status === "AuthExpired" && (
          <span className="foot-error" title={card.last_error ?? undefined}>凭证已失效，请重新授权</span>
        )}
        {card.status === "PermissionDenied" && (
          <span className="foot-error" title={card.last_error ?? undefined}>凭证权限不足</span>
        )}
        <span className="spacer" />
        {link && (
          <a
            className="detail-link"
            href={link}
            target="_blank"
            rel="noreferrer"
            onClick={(event) => {
              event.preventDefault();
              openExternal(link).catch((error) => console.error("打开详情链接失败", error));
            }}
          >
            查看详情 ↗
          </a>
        )}
      </div>
    </div>
  );
}
