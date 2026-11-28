//! AC-10 only. The raw response is borrowed in memory; only validated leaves
//! and reconstructed allowlisted containers can reach the sample writer.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fmt,
};

use serde::{de, Deserialize, Deserializer, Serialize};
use serde_json::{value::to_raw_value, value::RawValue, Value};
use sha2::{Digest, Sha256};

use super::{
    field, package_rows, personal, personal_with_totals, sum_packages, BalanceSource, Credits,
    QueryError, Readout, MAX_SUMMARY_ROWS,
};

pub(crate) const MAX_SAMPLE_BYTES: usize = 2 * 1024 * 1024;
const MAX_JSON_DEPTH: usize = 32;
const PROVIDER: &str = "workbuddy_cn";
const SCOPE: &str = "personal";
const ENDPOINT: &str = "/billing/meter/get-user-resource-summary";
const BALANCE_FIELDS: [&str; 4] = [
    "CycleTotalCapacity",
    "CycleUsedCapacity",
    "CycleFrozenCapacity",
    "CycleRemainCapacity",
];

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Rejection {
    UnsupportedShape,
    ReplayMismatch(ReplayDiagnostic),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EvidenceError {
    InvalidEvidence,
    ReadoutMismatch,
    DigestRequired,
    InvalidDigest,
    DigestMismatch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Source {
    Live,
    Synthetic,
}

impl Source {
    pub(crate) const BUILD: Self = if cfg!(feature = "workbuddy-desktop-qa-synthetic") {
        Self::Synthetic
    } else {
        Self::Live
    };

    fn deserialize_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match String::deserialize(deserializer)?.as_str() {
            "live" => Ok(Self::Live),
            "synthetic" => Ok(Self::Synthetic),
            _ => Err(de::Error::custom("invalid sample source")),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Receipt {
    version: u8,
    source: Source,
    sha256: String,
}

impl fmt::Display for Receipt {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let source = match self.source {
            Source::Live => "live",
            Source::Synthetic => "synthetic",
        };
        write!(
            out,
            "schema={} source={} sha256={}",
            self.version, source, self.sha256
        )
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SampleFile<'a> {
    schema_version: u8,
    #[serde(deserialize_with = "Source::deserialize_string")]
    source: Source,
    provider: &'a str,
    scope: &'a str,
    endpoint: &'a str,
    #[serde(borrow)]
    summary: &'a RawValue,
    #[serde(
        borrow,
        default,
        deserialize_with = "present_raw",
        skip_serializing_if = "Option::is_none"
    )]
    qa_replay: Option<&'a RawValue>,
}

fn present_raw<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<&'de RawValue>, D::Error> {
    <&RawValue>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct QaReplay {
    package_collision_groups: Vec<Vec<usize>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReplayReason {
    ProjectionDecode,
    PersonalRejected,
    ReadoutFieldsDiffer,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ReplayDiagnostic {
    pub reason: ReplayReason,
    pub projected_package_collision: bool,
    pub differing_fields: Vec<&'static str>,
}

fn differing_fields(original: &Readout, replayed: &Readout) -> Vec<&'static str> {
    [
        ("scope", original.scope != replayed.scope),
        ("available", original.available != replayed.available),
        ("source", original.source != replayed.source),
        ("packages", original.packages != replayed.packages),
        ("groups", original.groups != replayed.groups),
        ("expiry", original.expiry != replayed.expiry),
    ]
    .into_iter()
    .filter_map(|(field, differs)| differs.then_some(field))
    .collect()
}

fn projected_package_collision(
    original_summary: &RawValue,
    projected_rows: Option<&RawValue>,
) -> bool {
    let Ok(original) = serde_json::from_str::<Value>(original_summary.get()) else {
        return false;
    };
    let Some(original_rows) = original.get("Packages").and_then(Value::as_array) else {
        return false;
    };
    let Some(rows) =
        projected_rows.and_then(|rows| serde_json::from_str::<Vec<Value>>(rows.get()).ok())
    else {
        return false;
    };
    if original_rows.len() != rows.len() {
        return false;
    }
    // Match the live parser's comparison of normalized row JSON. Neither
    // representation leaves this diagnostic, only the collision predicate does.
    let mut seen = BTreeMap::new();
    original_rows.iter().zip(rows).any(|(before, after)| {
        let before = before.to_string();
        match seen.entry(after.to_string()) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(before);
                false
            }
            std::collections::btree_map::Entry::Occupied(entry) => entry.get() != &before,
        }
    })
}

struct WireObject<'a>(BTreeMap<String, &'a RawValue>);

impl<'de> Deserialize<'de> for WireObject<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor;
        impl<'de> de::Visitor<'de> for ObjectVisitor {
            type Value = WireObject<'de>;

            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("an object with unique keys")
            }

            fn visit_map<A: de::MapAccess<'de>>(
                self,
                mut access: A,
            ) -> Result<Self::Value, A::Error> {
                let mut fields = BTreeMap::new();
                while let Some((key, value)) = access.next_entry::<String, &RawValue>()? {
                    if fields.insert(key, value).is_some() {
                        return Err(de::Error::custom("duplicate key"));
                    }
                }
                Ok(WireObject(fields))
            }
        }
        deserializer.deserialize_map(ObjectVisitor)
    }
}

fn check_unique_tree(value: &RawValue, depth: usize) -> Result<(), Rejection> {
    if depth > MAX_JSON_DEPTH {
        return Err(Rejection::UnsupportedShape);
    }
    match value.get().as_bytes().first() {
        Some(b'{') => {
            let WireObject(fields) =
                serde_json::from_str(value.get()).map_err(|_| Rejection::UnsupportedShape)?;
            for child in fields.into_values() {
                check_unique_tree(child, depth + 1)?;
            }
        }
        Some(b'[') => {
            let rows: Vec<&RawValue> =
                serde_json::from_str(value.get()).map_err(|_| Rejection::UnsupportedShape)?;
            for child in rows {
                check_unique_tree(child, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn checked_json(bytes: &[u8]) -> Result<&RawValue, Rejection> {
    if bytes.len() > MAX_SAMPLE_BYTES {
        return Err(Rejection::UnsupportedShape);
    }
    let root =
        serde_json::from_slice::<&RawValue>(bytes).map_err(|_| Rejection::UnsupportedShape)?;
    check_unique_tree(root, 0)?;
    Ok(root)
}

type Projection<'a> = BTreeMap<&'static str, &'a RawValue>;

fn keep_amount<'a>(
    source: &WireObject<'a>,
    target: &mut Projection<'a>,
    key: &'static str,
) -> Result<(), Rejection> {
    if let Some(&raw) = source.0.get(key) {
        // A bounded string of 96 ASCII characters may have six-byte JSON
        // escapes. Keep its wire spelling only after validating the content.
        let text = raw.get();
        if text.len() > 96 * 6 + 2
            || (text != "null"
                && !matches!(text.as_bytes().first(), Some(b'"' | b'-' | b'0'..=b'9')))
        {
            return Err(Rejection::UnsupportedShape);
        }
        let value: Value = serde_json::from_str(text).map_err(|_| Rejection::UnsupportedShape)?;
        if !value.is_null() && Credits::parse(&value).is_none() {
            return Err(Rejection::UnsupportedShape);
        }
        target.insert(key, raw);
    }
    Ok(())
}

fn row(raw: &RawValue, group: bool, strict: bool) -> Result<Option<Projection<'_>>, Rejection> {
    if raw.get() == "null" {
        return Ok(None);
    }
    let source: WireObject<'_> =
        serde_json::from_str(raw.get()).map_err(|_| Rejection::UnsupportedShape)?;
    let mut kept = BTreeMap::new();
    if strict
        && source
            .0
            .keys()
            .any(|key| !BALANCE_FIELDS.contains(&key.as_str()) && !(group && key == "Kind"))
    {
        return Err(Rejection::UnsupportedShape);
    }
    for key in BALANCE_FIELDS {
        keep_amount(&source, &mut kept, key)?;
    }
    if group {
        if let Some(&kind) = source.0.get("Kind") {
            let kind_value: Option<String> =
                serde_json::from_str(kind.get()).map_err(|_| Rejection::UnsupportedShape)?;
            if !matches!(
                kind_value.as_deref(),
                None | Some("plan_base" | "plan_bonus" | "addon" | "benefit")
            ) {
                return Err(Rejection::UnsupportedShape);
            }
            kept.insert("Kind", kind);
        }
    }
    Ok(Some(kept))
}

fn project_summary(raw: &RawValue, strict: bool) -> Result<Box<RawValue>, Rejection> {
    let source: WireObject<'_> =
        serde_json::from_str(raw.get()).map_err(|_| Rejection::UnsupportedShape)?;
    if strict
        && source
            .0
            .keys()
            .any(|key| !matches!(key.as_str(), "TotalCredits" | "Packages" | "CreditGroups"))
    {
        return Err(Rejection::UnsupportedShape);
    }
    let mut amounts = BTreeMap::new();
    keep_amount(&source, &mut amounts, "TotalCredits")?;
    let mut projected: BTreeMap<_, _> = amounts
        .into_iter()
        .map(|(key, amount)| (key, amount.to_owned()))
        .collect();
    for (key, limit, group) in [
        ("Packages", MAX_SUMMARY_ROWS, false),
        ("CreditGroups", 16, true),
    ] {
        let Some(&raw) = source.0.get(key) else {
            continue;
        };
        let rows: Option<Vec<&RawValue>> =
            serde_json::from_str(raw.get()).map_err(|_| Rejection::UnsupportedShape)?;
        let kept = rows
            .map(|rows| {
                if rows.len() > limit {
                    return Err(Rejection::UnsupportedShape);
                }
                rows.into_iter()
                    .map(|item| row(item, group, strict))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?;
        projected.insert(
            key,
            to_raw_value(&kept).map_err(|_| Rejection::UnsupportedShape)?,
        );
    }
    to_raw_value(&projected).map_err(|_| Rejection::UnsupportedShape)
}

fn select_projection(
    wire: &[u8],
    original: &Readout,
) -> Result<(Box<RawValue>, Option<QaReplay>), Rejection> {
    #[derive(Deserialize)]
    struct Envelope<'a> {
        #[serde(borrow)]
        data: &'a RawValue,
    }

    let root = checked_json(wire)?;
    let envelope: Envelope<'_> =
        serde_json::from_str(root.get()).map_err(|_| Rejection::UnsupportedShape)?;
    let candidate = project_summary(envelope.data, false)?;
    let projected: WireObject<'_> =
        serde_json::from_str(candidate.get()).map_err(|_| Rejection::UnsupportedShape)?;
    let mismatch = |reason, differing_fields| {
        Rejection::ReplayMismatch(ReplayDiagnostic {
            reason,
            projected_package_collision: projected_package_collision(
                envelope.data,
                projected.0.get("Packages").copied(),
            ),
            differing_fields,
        })
    };
    let parsed: Value = serde_json::from_str(candidate.get())
        .map_err(|_| mismatch(ReplayReason::ProjectionDecode, Vec::new()))?;
    let replayed =
        personal(&parsed).map_err(|_| mismatch(ReplayReason::PersonalRejected, Vec::new()))?;
    if &replayed != original {
        let fields = differing_fields(original, &replayed);
        if fields == ["packages"]
            && original.source == BalanceSource::ReportedTotalCredits
            && original.packages.is_some()
        {
            let original_data =
                super::super::envelope(wire).map_err(|_| Rejection::UnsupportedShape)?;
            // The ordinary parser must attest to valid, pairwise distinct
            // originals before a replay position is assigned.
            if personal(&original_data).as_ref() == Ok(original) {
                let groups = collision_groups(&parsed);
                if !groups.is_empty() {
                    return Ok((
                        candidate,
                        Some(QaReplay {
                            package_collision_groups: groups,
                        }),
                    ));
                }
            }
        }
        return Err(mismatch(ReplayReason::ReadoutFieldsDiffer, fields));
    }
    Ok((candidate, None))
}

fn collision_groups(data: &Value) -> Vec<Vec<usize>> {
    let Ok(rows) = package_rows(data) else {
        return Vec::new();
    };
    let mut positions = BTreeMap::<String, Vec<usize>>::new();
    for (index, row) in rows.iter().enumerate() {
        positions.entry(row.to_string()).or_default().push(index);
    }
    let mut groups: Vec<_> = positions
        .into_values()
        .filter(|rows| rows.len() > 1)
        .collect();
    groups.sort_unstable();
    groups
}

#[derive(Eq, Hash, PartialEq)]
enum ReplayPackageKey {
    Wire(String),
    CollisionPosition(usize),
}

fn decode_named_object<'a, T: Deserialize<'a>>(raw: &'a RawValue) -> Result<T, EvidenceError> {
    // Serde's derived struct decoder also accepts a positional sequence.
    if !raw.get().starts_with('{') {
        return Err(EvidenceError::InvalidEvidence);
    }
    serde_json::from_str(raw.get()).map_err(|_| EvidenceError::InvalidEvidence)
}

fn replay_v2(data: &Value, metadata: &RawValue) -> Result<Readout, EvidenceError> {
    let metadata: QaReplay = decode_named_object(metadata)?;
    // Exact equality also enforces complete coverage, row bounds, strict
    // ordering, and disjoint groups. No key is assigned to singleton rows.
    let groups = collision_groups(data);
    if groups.is_empty() || metadata.package_collision_groups != groups {
        return Err(EvidenceError::InvalidEvidence);
    }
    let positions: BTreeSet<_> = groups.into_iter().flatten().collect();
    let rows = package_rows(data).map_err(|_| EvidenceError::InvalidEvidence)?;
    let mut seen = HashSet::new();
    let totals = sum_packages(rows.iter().enumerate().map(|(index, row)| {
        let key = if positions.contains(&index) {
            ReplayPackageKey::CollisionPosition(index)
        } else {
            ReplayPackageKey::Wire(row.to_string())
        };
        seen.insert(key)
            .then_some(row)
            .ok_or(QueryError::InvalidResponse)
    }));
    let reported = field(data, "TotalCredits").map_err(|_| EvidenceError::InvalidEvidence)?;
    let readout =
        personal_with_totals(data, reported, totals).map_err(|_| EvidenceError::InvalidEvidence)?;
    if readout.source != BalanceSource::ReportedTotalCredits || readout.packages.is_none() {
        return Err(EvidenceError::InvalidEvidence);
    }
    Ok(readout)
}

fn decode_sample(bytes: &[u8]) -> Result<(SampleFile<'_>, Readout), EvidenceError> {
    let raw = checked_json(bytes).map_err(|_| EvidenceError::InvalidEvidence)?;
    let file: SampleFile<'_> = decode_named_object(raw)?;
    if file.provider != PROVIDER || file.scope != SCOPE || file.endpoint != ENDPOINT {
        return Err(EvidenceError::InvalidEvidence);
    }
    project_summary(file.summary, true).map_err(|_| EvidenceError::InvalidEvidence)?;
    let data = serde_json::from_str::<Value>(file.summary.get())
        .map_err(|_| EvidenceError::InvalidEvidence)?;
    let readout = match (file.schema_version, file.qa_replay) {
        (1, None) => personal(&data).map_err(|_| EvidenceError::InvalidEvidence)?,
        (2, Some(metadata)) => replay_v2(&data, metadata)?,
        _ => return Err(EvidenceError::InvalidEvidence),
    };
    Ok((file, readout))
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn receipt(file: &SampleFile<'_>, sha256: String) -> Receipt {
    Receipt {
        version: file.schema_version,
        source: file.source,
        sha256,
    }
}

pub(crate) fn encode_sample(wire: &[u8], original: &Readout) -> Result<Vec<u8>, Rejection> {
    let (summary, replay) = select_projection(wire, original)?;
    let metadata = replay
        .as_ref()
        .map(to_raw_value)
        .transpose()
        .map_err(|_| Rejection::UnsupportedShape)?;
    let file = SampleFile {
        schema_version: if metadata.is_some() { 2 } else { 1 },
        source: Source::BUILD,
        provider: PROVIDER,
        scope: SCOPE,
        endpoint: ENDPOINT,
        summary: &summary,
        qa_replay: metadata.as_deref(),
    };
    let mut bytes = serde_json::to_vec_pretty(&file).map_err(|_| Rejection::UnsupportedShape)?;
    bytes.push(b'\n');
    if bytes.len() > MAX_SAMPLE_BYTES {
        return Err(Rejection::UnsupportedShape);
    }
    Ok(bytes)
}

pub(crate) fn verify_capture(bytes: &[u8], original: &Readout) -> Result<Receipt, EvidenceError> {
    let (file, replayed) = decode_sample(bytes)?;
    if file.source != Source::BUILD || &replayed != original {
        return Err(EvidenceError::ReadoutMismatch);
    }
    Ok(receipt(&file, digest(bytes)))
}

pub(crate) fn expected_sha(expected: Option<&str>) -> Result<&str, EvidenceError> {
    let expected = expected.ok_or(EvidenceError::DigestRequired)?;
    if expected.len() != 64
        || !expected
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(EvidenceError::InvalidDigest);
    }
    Ok(expected)
}

pub(crate) fn replay_registered(
    bytes: &[u8],
    expected: Option<&str>,
) -> Result<Receipt, EvidenceError> {
    let expected = expected_sha(expected)?;
    if bytes.len() > MAX_SAMPLE_BYTES {
        return Err(EvidenceError::InvalidEvidence);
    }
    let actual = digest(bytes);
    if actual != expected {
        return Err(EvidenceError::DigestMismatch);
    }
    let (file, _) = decode_sample(bytes)?;
    Ok(receipt(&file, actual))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::workbuddy::envelope;

    fn project(wire: &[u8]) -> Result<Box<RawValue>, Rejection> {
        let readout = personal(&envelope(wire).unwrap()).unwrap();
        select_projection(wire, &readout).map(|(summary, _)| summary)
    }

    #[test]
    fn keeps_wire_numbers_quoted_numbers_and_escapes() {
        let sample = project(br#"{"code":0,"data":{"TotalCredits":1E3,"CreditGroups":[{"Kind":"benefit","CycleRemainCapacity":"\u0031E3"}]}}"#).unwrap();
        assert!(sample.get().contains(r#""TotalCredits":1E3"#));
        assert!(sample.get().contains(r#""CycleRemainCapacity":"\u0031E3""#));
    }

    #[test]
    fn keeps_absence_explicit_null_and_null_rows_distinct() {
        let sample = project(
            br#"{"code":0,"data":{"TotalCredits":5,"Packages":null,"CreditGroups":[null]}}"#,
        )
        .unwrap();
        assert_eq!(
            sample.get(),
            r#"{"CreditGroups":[null],"Packages":null,"TotalCredits":5}"#
        );
        let sample = project(br#"{"code":0,"data":{"TotalCredits":5,"Packages":[]}}"#).unwrap();
        assert_eq!(sample.get(), r#"{"Packages":[],"TotalCredits":5}"#);
    }

    #[test]
    fn rejects_ambiguous_packages_after_removing_identifiers() {
        let wire = br#"{"code":0,"data":{"Packages":[{"PackageCode":"one","CycleRemainCapacity":3},{"PackageCode":"two","CycleRemainCapacity":3}]}}"#;
        let readout = personal(&envelope(wire).unwrap()).unwrap();
        assert_eq!(readout.available.to_string(), "6");
        assert_eq!(
            encode_sample(wire, &readout).unwrap_err(),
            Rejection::ReplayMismatch(ReplayDiagnostic {
                reason: ReplayReason::PersonalRejected,
                projected_package_collision: true,
                differing_fields: vec![],
            })
        );
    }

    #[test]
    fn reported_total_collision_preserves_complete_readout_and_raw_leaves() {
        let wire = br#"{"code":0,"data":{"TotalCredits":1E1,"Packages":[
            {"PackageCode":"secret-a","CycleRemainCapacity":2,"CycleUsedCapacity":0,"CycleTotalCapacity":"2.0000","CycleFrozenCapacity":null},
            {"PackageCode":"secret-b","CycleRemainCapacity":"3e0","CycleUsedCapacity":1,"CycleTotalCapacity":4},
            {"PackageCode":"secret-c","CycleRemainCapacity":2,"CycleUsedCapacity":0,"CycleTotalCapacity":"2.0000","CycleFrozenCapacity":null},
            {"PackageCode":"secret-d","CycleRemainCapacity":"3e0","CycleUsedCapacity":1,"CycleTotalCapacity":4},
            {"PackageCode":"secret-e","CycleRemainCapacity":0,"CycleTotalCapacity":0,"CycleUsedCapacity":0}
        ],"CreditGroups":[{"Kind":"benefit","CycleRemainCapacity":"\u0031","CycleUsedCapacity":0}]}}"#;
        let original = personal(&envelope(wire).unwrap()).unwrap();
        assert!(original.packages.is_some() && original.groups.is_some());
        let bytes = encode_sample(wire, &original).unwrap();
        let (file, replayed) = decode_sample(&bytes).unwrap();
        assert_eq!(file.schema_version, 2);
        assert_eq!(replayed, original);
        let summary = file.summary.get();
        for fragment in [
            r#""TotalCredits":1E1"#,
            r#""CycleTotalCapacity":"2.0000""#,
            r#""CycleRemainCapacity":"\u0031""#,
            r#""CycleFrozenCapacity":null"#,
        ] {
            assert!(summary.contains(fragment));
        }
        let summary: Value = serde_json::from_str(summary).unwrap();
        assert_eq!(summary["Packages"][1]["CycleRemainCapacity"], "3e0");
        assert!(summary["Packages"][1].get("CycleFrozenCapacity").is_none());
        assert_eq!(summary["Packages"][4]["CycleRemainCapacity"], 0);
        assert_eq!(
            file.qa_replay.unwrap().get(),
            r#"{"package_collision_groups":[[0,2],[1,3]]}"#
        );
        let saved = String::from_utf8(bytes.clone()).unwrap();
        assert!(!saved.contains("secret") && !saved.contains("PackageCode"));
        assert_eq!(
            verify_capture(&bytes, &original).unwrap(),
            replay_registered(&bytes, Some(&digest(&bytes))).unwrap()
        );
    }

    #[test]
    fn readout_diagnostic_distinguishes_noncollision_and_original_duplicate() {
        let wire = br#"{"code":0,"data":{"TotalCredits":6,"Packages":[{"CycleRemainCapacity":3},{"CycleRemainCapacity":3}]}}"#;
        let mut original = personal(&envelope(wire).unwrap()).unwrap();
        let bytes = encode_sample(wire, &original).unwrap();
        let (file, decoded) = decode_sample(&bytes).unwrap();
        assert_eq!(file.schema_version, 1);
        assert!(file.qa_replay.is_none() && decoded.packages.is_none());
        assert_eq!(decoded, original);
        original.source = super::super::BalanceSource::PackageSum;
        assert_eq!(
            encode_sample(wire, &original).unwrap_err(),
            Rejection::ReplayMismatch(ReplayDiagnostic {
                reason: ReplayReason::ReadoutFieldsDiffer,
                projected_package_collision: false,
                differing_fields: vec!["source"],
            })
        );
    }

    #[test]
    fn rejects_unrepresentable_known_fields_without_coercion() {
        for wire in [
            br#"{"code":0,"data":{"TotalCredits":5,"Packages":[42]}}"#.as_slice(),
            br#"{"code":0,"data":{"TotalCredits":5,"Packages":[{"CycleUsedCapacity":"private text"}]}}"#,
            br#"{"code":0,"data":{"TotalCredits":5,"Packages":[{"CycleUsedCapacity":{"$serde_json::private::Number":"1"}}]}}"#,
            br#"{"code":0,"data":{"TotalCredits":5,"CreditGroups":[{"Kind":"private text","CycleRemainCapacity":1}]}}"#,
        ] {
            assert_eq!(project(wire).unwrap_err(), Rejection::UnsupportedShape);
        }
    }

    const COLLISION: &[u8] = br#"{"code":0,"data":{"TotalCredits":6,"Packages":[{"PackageCode":"synthetic-a","CycleRemainCapacity":3},{"PackageCode":"synthetic-b","CycleRemainCapacity":3}],"CreditGroups":[{"Kind":"benefit","CycleRemainCapacity":1}]}}"#;

    fn original(wire: &[u8]) -> Readout {
        personal(&envelope(wire).unwrap()).unwrap()
    }

    fn collision_bytes() -> Vec<u8> {
        encode_sample(COLLISION, &original(COLLISION)).unwrap()
    }

    #[test]
    fn v2_requires_only_packages_to_differ_and_verified_original_rows() {
        let mut live = original(COLLISION);
        live.groups = None;
        assert_eq!(
            encode_sample(COLLISION, &live).unwrap_err(),
            Rejection::ReplayMismatch(ReplayDiagnostic {
                reason: ReplayReason::ReadoutFieldsDiffer,
                projected_package_collision: true,
                differing_fields: vec!["packages", "groups"],
            })
        );

        for wire in [
            br#"{"code":0,"data":{"TotalCredits":9,"Packages":[{"PackageCode":"a","CycleRemainCapacity":3},{"PackageCode":"a","CycleRemainCapacity":3},{"PackageCode":"b","CycleRemainCapacity":3}]}}"#.as_slice(),
            br#"{"code":0,"data":{"TotalCredits":6,"Packages":[{"PackageCode":"a","CycleRemainCapacity":3},null,{"PackageCode":"b","CycleRemainCapacity":3}]}}"#,
            br#"{"code":0,"data":{"TotalCredits":7,"Packages":[{"PackageCode":"a","CycleRemainCapacity":3},{"PackageCode":"b","CycleRemainCapacity":3}]}}"#,
        ] {
            let live = original(wire);
            assert!(live.packages.is_none());
            let bytes = encode_sample(wire, &live).unwrap();
            let (file, replayed) = decode_sample(&bytes).unwrap();
            assert_eq!(file.schema_version, 1);
            assert!(file.qa_replay.is_none());
            assert_eq!(replayed, live);
        }
    }

    #[test]
    fn capture_checks_all_readout_fields_and_nested_optional_amounts() {
        let bytes = collision_bytes();
        let mut expected = original(COLLISION);
        expected.scope = super::super::Scope::TeamMember;
        assert_eq!(
            verify_capture(&bytes, &expected),
            Err(EvidenceError::ReadoutMismatch)
        );
        let mut expected = original(COLLISION);
        expected.available = Credits(1);
        assert_eq!(
            verify_capture(&bytes, &expected),
            Err(EvidenceError::ReadoutMismatch)
        );
        let mut expected = original(COLLISION);
        expected.source = BalanceSource::PackageSum;
        assert_eq!(
            verify_capture(&bytes, &expected),
            Err(EvidenceError::ReadoutMismatch)
        );
        let mut expected = original(COLLISION);
        expected.packages.as_mut().unwrap().frozen = Some(Credits::default());
        assert_eq!(
            verify_capture(&bytes, &expected),
            Err(EvidenceError::ReadoutMismatch)
        );
        let mut expected = original(COLLISION);
        expected
            .groups
            .as_mut()
            .unwrap()
            .get_mut(&super::super::Group::Benefit)
            .unwrap()
            .used = Some(Credits::default());
        assert_eq!(
            verify_capture(&bytes, &expected),
            Err(EvidenceError::ReadoutMismatch)
        );
        let mut expected = original(COLLISION);
        expected.expiry = super::super::Expiry::NoPositiveExpiringCredits;
        assert_eq!(
            verify_capture(&bytes, &expected),
            Err(EvidenceError::ReadoutMismatch)
        );
    }

    #[test]
    fn registered_replay_rejects_structural_changes_even_with_a_matching_digest() {
        let bytes = collision_bytes();
        let valid = serde_json::from_slice::<Value>(&bytes).unwrap();
        use serde_json::json;

        for metadata in [
            json!(null),
            json!({}),
            json!({"package_collision_groups":[]}),
            json!({"package_collision_groups":[[1,0]]}),
            json!({"package_collision_groups":[[0,0]]}),
            json!({"package_collision_groups":[[0,1],[0,1]]}),
            json!({"package_collision_groups":[[0,2]]}),
            json!({"package_collision_groups":[[-1,1]]}),
            json!({"package_collision_groups":[["0",1]]}),
            json!({"package_collision_groups":[[0.0,1]]}),
            json!({"package_collision_groups":[[0,1]],"extra":1}),
        ] {
            let mut invalid = valid.clone();
            invalid["qa_replay"] = metadata;
            assert_invalid_with_confirming_digest(&serde_json::to_vec(&invalid).unwrap());
        }
        for (field, value) in [
            ("source", json!("other")),
            ("scope", json!("team")),
            ("provider", json!("other")),
            ("endpoint", json!("/other")),
            ("schema_version", json!(1)),
            ("schema_version", json!(3)),
            ("unknown", json!(true)),
        ] {
            let mut invalid = valid.clone();
            invalid[field] = value;
            assert_invalid_with_confirming_digest(&serde_json::to_vec(&invalid).unwrap());
        }
        for path in ["Packages", "CreditGroups"] {
            let mut invalid = valid.clone();
            invalid["summary"][path][0]["Unexpected"] = json!(true);
            assert_invalid_with_confirming_digest(&serde_json::to_vec(&invalid).unwrap());
        }
        let mut invalid = valid.clone();
        invalid["summary"]["Packages"][1]["CycleRemainCapacity"] = json!("3");
        assert_invalid_with_confirming_digest(&serde_json::to_vec(&invalid).unwrap());
        let mut invalid = valid;
        invalid.as_object_mut().unwrap().remove("qa_replay");
        assert_invalid_with_confirming_digest(&serde_json::to_vec(&invalid).unwrap());
        let v1_with_null = br#"{"schema_version":1,"source":"synthetic","provider":"workbuddy_cn","scope":"personal","endpoint":"/billing/meter/get-user-resource-summary","summary":{"TotalCredits":0},"qa_replay":null}"#;
        assert_invalid_with_confirming_digest(v1_with_null);
    }

    fn assert_invalid_with_confirming_digest(bytes: &[u8]) {
        assert_eq!(
            replay_registered(bytes, Some(&digest(bytes))),
            Err(EvidenceError::InvalidEvidence)
        );
    }

    #[test]
    fn evidence_requires_named_objects_and_string_source() {
        use serde_json::json;

        let candidate = collision_bytes();
        let valid: Value = serde_json::from_slice(&candidate).unwrap();
        let prefix = [
            valid["source"].clone(),
            valid["provider"].clone(),
            valid["scope"].clone(),
            valid["endpoint"].clone(),
            valid["summary"].clone(),
        ];
        for version in [1, 2] {
            let mut positional = vec![json!(version)];
            positional.extend(prefix.iter().cloned());
            if version == 2 {
                positional.push(valid["qa_replay"].clone());
            }
            assert_invalid_with_confirming_digest(&serde_json::to_vec(&positional).unwrap());
            let mut named = valid.clone();
            named["schema_version"] = json!(version);
            if version == 1 {
                named.as_object_mut().unwrap().remove("qa_replay");
            }
            for source in ["live", "synthetic"] {
                named["source"] = json!(source);
                let bytes = serde_json::to_vec(&named).unwrap();
                assert!(replay_registered(&bytes, Some(&digest(&bytes))).is_ok());
            }
        }
        for value in [json!(null), json!(7), json!("file"), json!([]), json!({})] {
            assert_invalid_with_confirming_digest(&serde_json::to_vec(&value).unwrap());
        }
        for value in [
            json!(null),
            json!(7),
            json!("replay"),
            json!({}),
            json!([[[0, 1]]]),
        ] {
            let mut malformed = valid.clone();
            malformed["qa_replay"] = value;
            assert_invalid_with_confirming_digest(&serde_json::to_vec(&malformed).unwrap());
        }
        for value in [
            json!(null),
            json!(7),
            json!(true),
            json!(["live"]),
            json!({}),
            json!({"synthetic":null}),
            json!({"live":null}),
            json!({"live":null,"synthetic":null}),
        ] {
            let mut malformed = valid.clone();
            malformed["source"] = value;
            assert_invalid_with_confirming_digest(&serde_json::to_vec(&malformed).unwrap());
        }
    }

    #[test]
    fn recursive_duplicates_rejected_in_wire_and_registered_file() {
        let wire = br#"{"code":0,"data":{"TotalCredits":6,"Packages":[{"hidden":{"k":0,"\u006b":1},"CycleRemainCapacity":6}]}}"#;
        assert_eq!(
            encode_sample(wire, &original(wire)),
            Err(Rejection::UnsupportedShape)
        );
        let bytes = collision_bytes();
        let text = std::str::from_utf8(&bytes).unwrap();
        for (needle, altered) in [
            (
                r#""scope": "personal""#,
                r#""scope": "personal","scope":"personal""#,
            ),
            (
                r#""TotalCredits":6"#,
                r#""TotalCredits":0,"\u0054otalCredits":6"#,
            ),
            (
                r#""CycleRemainCapacity":3"#,
                r#""CycleRemainCapacity":0,"CycleRemainCapacity":3"#,
            ),
            (r#""Kind":"benefit""#, r#""Kind":null,"Kind":"benefit""#),
            (
                r#""package_collision_groups":[[0,1]]"#,
                r#""package_collision_groups":[],"package_collision_groups":[[0,1]]"#,
            ),
        ] {
            assert!(text.contains(needle));
            assert_invalid_with_confirming_digest(text.replace(needle, altered).as_bytes());
        }
    }

    #[test]
    fn offline_replay_requires_independently_registered_bytes() {
        let bytes = collision_bytes();
        let trusted = digest(&bytes);
        assert_eq!(
            replay_registered(&bytes, None),
            Err(EvidenceError::DigestRequired)
        );
        assert_eq!(
            replay_registered(&bytes, Some("bad")),
            Err(EvidenceError::InvalidDigest)
        );
        assert_eq!(
            replay_registered(&bytes, Some(&"0".repeat(64))),
            Err(EvidenceError::DigestMismatch)
        );
        assert!(replay_registered(&bytes, Some(&trusted)).is_ok());
        // Same numeric readout, different allowed wire spelling. Structure or
        // a freshly calculated digest cannot authenticate post-registration edits.
        let changed = std::str::from_utf8(&bytes)
            .unwrap()
            .replace(r#""TotalCredits":6"#, r#""TotalCredits":6E0"#);
        assert!(verify_capture(changed.as_bytes(), &original(COLLISION)).is_ok());
        assert_eq!(
            replay_registered(changed.as_bytes(), Some(&trusted)),
            Err(EvidenceError::DigestMismatch)
        );
        let mut edited: Value = serde_json::from_slice(&bytes).unwrap();
        edited["schema_version"] = serde_json::json!(1);
        edited.as_object_mut().unwrap().remove("qa_replay");
        assert_eq!(
            replay_registered(&serde_json::to_vec(&edited).unwrap(), Some(&trusted)),
            Err(EvidenceError::DigestMismatch)
        );
    }

    #[test]
    fn bounded_file_groups_and_package_indices() {
        use serde_json::json;
        let mut rows: Vec<Value> = (0..MAX_SUMMARY_ROWS - 2)
            .map(|i| json!({"CycleRemainCapacity":i}))
            .collect();
        for label in ["a", "b"] {
            rows.push(json!({"CycleRemainCapacity":0, "Ignored":label}));
        }
        let wire_for = |rows: &[Value]| {
            serde_json::to_vec(&json!({"code":0,"data":{
                "TotalCredits":(0..MAX_SUMMARY_ROWS - 2).sum::<usize>(), "Packages":rows
            }}))
            .unwrap()
        };
        let wire = wire_for(&rows);
        let bytes = encode_sample(&wire, &original(&wire)).unwrap();
        let mut valid: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            valid["qa_replay"]["package_collision_groups"],
            json!([[0, 510, 511]])
        );
        valid["qa_replay"]["package_collision_groups"] = json!([[0, 510, 512]]);
        assert_invalid_with_confirming_digest(&serde_json::to_vec(&valid).unwrap());
        rows.push(json!({"CycleRemainCapacity":0}));
        let oversized = wire_for(&rows);
        assert_eq!(
            encode_sample(&oversized, &original(&oversized)),
            Err(Rejection::UnsupportedShape)
        );
        let too_big = vec![b' '; MAX_SAMPLE_BYTES + 1];
        assert_invalid_with_confirming_digest(&too_big);
        assert_eq!(
            encode_sample(&too_big, &original(COLLISION)),
            Err(Rejection::UnsupportedShape)
        );
        let groups = vec![Value::Null; 17];
        let wire =
            serde_json::to_vec(&json!({"code":0,"data":{"TotalCredits":0,"CreditGroups":groups}}))
                .unwrap();
        assert_eq!(
            encode_sample(&wire, &original(&wire)),
            Err(Rejection::UnsupportedShape)
        );
    }
}
