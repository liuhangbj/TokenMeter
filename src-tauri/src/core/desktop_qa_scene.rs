//! Fixed display scenarios for the synthetic QA binary only.

use super::super::providers::{
    presentation::{AccountCardModel, CardItem, CardPrimary, CardProvider},
    Brand, ExactDecimal, HealthStatus, QuotaUnit,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scene {
    Empty,
    Single,
    Matrix,
}

impl Scene {
    pub(crate) fn parse(flag: &str) -> Option<Self> {
        match flag {
            "--qa-fixture=empty" => Some(Self::Empty),
            "--qa-fixture=single" => Some(Self::Single),
            "--qa-fixture=matrix" => Some(Self::Matrix),
            _ => None,
        }
    }

    pub(crate) fn cards(self, now: i64) -> Vec<AccountCardModel> {
        if self == Self::Empty {
            return vec![];
        }
        let mut long = card(
            "long",
            "合成超长积分",
            Some("999999999999999999999.5"),
            HealthStatus::Ok,
            now,
        );
        long.items = vec![
            CardItem::Quota {
                label: "合成模型 · Extended-context multi-window quota · 超长模型标签".into(),
                used_percent: Some(74.0),
                used: None,
                limit: None,
                unit: QuotaUnit::Percent,
                reset_at: Some(now + 6 * 86_400 + 23 * 3_600 + 59 * 60),
            },
            CardItem::Quota {
                label: "合成短模型".into(),
                used_percent: Some(24.0),
                used: Some(12.0),
                limit: Some(50.0),
                unit: QuotaUnit::Requests,
                reset_at: Some(now + 5 * 60),
            },
            CardItem::Balance {
                label: "合成资源包精确额度".into(),
                value: None,
                unit: QuotaUnit::Credits,
                exact_decimal: Some(credit("9007199254740993.123456789012345678")),
                expires_at: Some(now + 7 * 86_400),
            },
        ];
        if self == Self::Single {
            return vec![long];
        }
        let unknown = card("unknown", "合成未知余额", None, HealthStatus::Unknown, 0);
        let expired = card("expired", "合成过期", None, HealthStatus::AuthExpired, 0);
        let mut stale = card(
            "stale",
            "合成刷新失败",
            Some("5432.49"),
            HealthStatus::NetworkError,
            now - 3_600,
        );
        stale.last_error = Some("合成 QA：只读刷新失败".into());
        vec![long, unknown, expired, stale]
    }
}

fn credit(value: &str) -> ExactDecimal {
    ExactDecimal::try_from(value.to_owned()).expect("fixed fixture decimal")
}

fn card(
    id: &'static str,
    label: &'static str,
    amount: Option<&'static str>,
    status: HealthStatus,
    fetched_at: i64,
) -> AccountCardModel {
    AccountCardModel {
        account_id: format!("qa-scene-{id}"),
        account_label: None,
        query_scope: None,
        provider: CardProvider {
            id: "qa-fixture".into(),
            name: label.into(),
            brand: Brand::WorkBuddy.style(),
            detail_url: None,
        },
        plan: None,
        primary: CardPrimary {
            label: "可用积分".into(),
            value: None,
            exact_decimal: amount.map(credit),
            unit: Some(QuotaUnit::Credits),
            health_used_percent: None,
        },
        items: vec![],
        status,
        fetched_at,
        last_error: None,
        can_reauthorize: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scenes_use_the_standard_card_contract_and_only_fixed_inputs() {
        assert!(Scene::parse("--qa-fixture=/tmp/input").is_none());
        assert!(Scene::Empty.cards(1_900_000_000).is_empty());
        let [single] = Scene::Single.cards(1_900_000_000).try_into().unwrap();
        let matrix = Scene::Matrix.cards(1_900_000_000);
        assert_eq!(matrix.len(), 4);
        assert_eq!(single.account_id, matrix[0].account_id);
        let encoded = serde_json::to_value(&matrix).unwrap();
        assert_eq!(
            encoded[0]["primary"]["exact_decimal"],
            "999999999999999999999.5"
        );
        assert_eq!(encoded[0]["items"][0]["reset_at"], 1_900_604_740_i64);
        assert!(encoded[1]["primary"].get("exact_decimal").is_none());
        assert!(matches!(matrix[2].status, HealthStatus::AuthExpired));
        assert!(matches!(matrix[3].status, HealthStatus::NetworkError));
        assert!(matrix
            .iter()
            .all(|card| card.provider.detail_url.is_none() && !card.can_reauthorize));
    }
}
