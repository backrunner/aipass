//! ZCode Start Plan balance and Individual/Team GLM Coding Plan quota windows.
use super::*;

pub(super) async fn start_balance(c: &Context, st: &Value) -> Result<Value> {
    data(request(
        c,
        reqwest::Method::GET,
        &format!("{ZCODE}/api/v1/zcode-plan/billing/balance?app_version={APP_VERSION}"),
        &format!("Bearer {}", s(st, "jwt")),
        s(st, "device"),
    ))
    .await
}

fn printable_header_id(v: &Value) -> Option<String> {
    let raw = v.as_str()?.trim();
    if !raw.is_empty() && raw.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        Some(raw.to_owned())
    } else {
        None
    }
}

pub(super) fn extract_team_projects(info: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for org in info["organizations"].as_array().into_iter().flatten() {
        let Some(org_id) = printable_header_id(&org["organizationId"]) else {
            continue;
        };
        for proj in org["projects"].as_array().into_iter().flatten() {
            let is_team = proj["projectType"] == 2 || proj["projectType"] == "2";
            let Some(proj_id) = printable_header_id(&proj["projectId"]) else {
                continue;
            };
            if is_team && !out.contains(&(org_id.clone(), proj_id.clone())) {
                out.push((org_id.clone(), proj_id));
            }
        }
    }
    out
}

fn parse_coding_windows(d: &Value) -> Value {
    let mut windows = Vec::new();
    for x in d["limits"].as_array().into_iter().flatten() {
        let unit = x["unit"].as_u64().unwrap_or(0);
        let n = x["number"]
            .as_u64()
            .unwrap_or(if unit == 3 { 5 } else { 1 })
            .max(1);
        let span = quota_span(unit, n);
        let total = number(&x["usage"]);
        let used = if let Some(t) = total.filter(|t| *t > 0.0) {
            number(&x["remaining"])
                .map(|r| 100.0 * (t - r) / t)
                .or(number(&x["percentage"]))
                .or_else(|| number(&x["currentValue"]).map(|u| 100.0 * u / t))
        } else {
            number(&x["percentage"])
        };
        windows.push(json!({
            "name": if x["type"] == "TIME_LIMIT" {
                "MCP · Month".to_owned()
            } else {
                format!("{} hours", span / 3600)
            },
            "used": used,
            "span": span,
            "aside": x["type"] == "TIME_LIMIT" || total == Some(0.0),
            "resetsAt": iso_ms(number(&x["nextResetTime"]).unwrap_or(0.0)),
        }));
    }
    let level = s(d, "level");
    let plan = if level.is_empty() {
        "GLM Coding Plan".to_owned()
    } else {
        format!("GLM Coding {level}")
    };
    json!({"plan": plan, "windows": windows})
}

async fn query_team_quota_with_discovery(
    c: &Context,
    st: &Value,
    explicit_team: Option<(String, String)>,
) -> Option<Value> {
    let site = s(st, "site");
    let roots: &[&str] = if site == "bigmodel" {
        &["https://bigmodel.cn", "https://open.bigmodel.cn"]
    } else {
        &["https://api.z.ai"]
    };
    let candidates = if let Some(pair) = explicit_team {
        vec![pair]
    } else {
        let mut discovered = Vec::new();
        for host in roots {
            if let Ok(info) = data(request(
                c,
                reqwest::Method::GET,
                &format!("{host}/api/biz/customer/getCustomerInfo"),
                s(st, "key"),
                s(st, "device"),
            ))
            .await
            {
                discovered = extract_team_projects(&info);
                if !discovered.is_empty() {
                    break;
                }
            }
        }
        discovered
    };
    for (org, project) in candidates.into_iter().take(8) {
        let scoped = json!({
            "site": site,
            "org": org,
            "project": project,
            "key": st["key"],
            "device": st["device"],
        });
        for host in roots {
            if let Ok(d) = data(team(
                request(
                    c,
                    reqwest::Method::GET,
                    &format!("{host}/api/monitor/usage/quota/limit?type=2"),
                    s(&scoped, "key"),
                    s(&scoped, "device"),
                ),
                &scoped,
            ))
            .await
            {
                if d["limits"].as_array().is_some_and(|a| !a.is_empty()) {
                    return Some(d);
                }
            }
        }
    }
    None
}

pub(super) async fn usage(c: &mut Context) -> Result<Value> {
    let st = state(c)?;
    let mut windows = vec![];
    if start(c, &st).await? {
        let b = start_balance(c, &st).await?;
        for x in b["balances"].as_array().into_iter().flatten() {
            let total = number(&x["total_units"]);
            let used =
                number(&x["used_units"]).or_else(|| Some(total? - number(&x["remaining_units"])?));
            let expired = b["plans"].as_array().into_iter().flatten().any(|p| {
                p["user_plan_id"] == x["user_plan_id"]
                    && (s(p, "status") == "expired"
                        || number(&p["ends_at"]).is_some_and(|t| t * 1000.0 <= now() as f64))
            });
            if expired {
                continue;
            }
            if let (Some(t), Some(u)) = (total.filter(|v| *v > 0.0), used) {
                let models: Vec<_> = x["capabilities"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim_start_matches("model:"))
                    .collect();
                windows.push(json!({
                    "name": x["show_name"].as_str().unwrap_or("Credits"),
                    "used": 100.0 * u / t,
                    "models": models,
                    "resetsAt": iso_ms(number(&x["expires_at"]).unwrap_or(0.0) * 1000.0)
                }));
            }
        }
        return Ok(json!({"plan":"Start Plan","windows":windows}));
    }

    let explicit_meta_team = if c.auth["type"] == "api" {
        printable_header_id(&c.auth["metadata"]["org"])
            .zip(printable_header_id(&c.auth["metadata"]["project"]))
    } else {
        None
    };
    if let Some(pair) = explicit_meta_team.clone() {
        if let Some(d) = query_team_quota_with_discovery(c, &st, Some(pair)).await {
            return Ok(parse_coding_windows(&d));
        }
    }

    let suffix = if s(&st, "org").is_empty() {
        ""
    } else {
        "?type=2"
    };
    let primary = data(team(
        request(
            c,
            reqwest::Method::GET,
            &format!(
                "{}/api/monitor/usage/quota/limit{suffix}",
                root(s(&st, "site"))
            ),
            s(&st, "key"),
            s(&st, "device"),
        ),
        &st,
    ))
    .await;

    match primary {
        Ok(d)
            if d["limits"].as_array().is_some_and(|a| !a.is_empty())
                || !s(&st, "org").is_empty() =>
        {
            Ok(parse_coding_windows(&d))
        }
        other => {
            if c.auth["type"] == "api" && s(&st, "org").is_empty() {
                if let Some(team_d) = query_team_quota_with_discovery(c, &st, None).await {
                    return Ok(parse_coding_windows(&team_d));
                }
            }
            let d = other?;
            Ok(parse_coding_windows(&d))
        }
    }
}

pub(super) fn quota_span(unit: u64, count: u64) -> u64 {
    // Zhipu has returned both number=1 and number=7 for a single week.
    if unit == 6 {
        return 604800;
    }
    count.saturating_mul(match unit {
        1 => 60,
        3 => 3600,
        4 => 86400,
        5 => 2592000,
        _ => 0,
    })
}

fn iso_ms(ms: f64) -> Value {
    if ms <= 0.0 {
        return Value::Null;
    }
    time::OffsetDateTime::from_unix_timestamp((ms / 1000.0) as i64)
        .ok()
        .and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .map(Value::String)
        .unwrap_or(Value::Null)
}

#[cfg(test)]
mod usage_tests {
    use super::*;

    #[test]
    fn weekly_quota_is_one_week_for_both_vendor_number_encodings() {
        assert_eq!(quota_span(6, 1), 604800);
        assert_eq!(quota_span(6, 7), 604800);
        assert_eq!(quota_span(3, 5), 18000);
    }

    #[test]
    fn team_project_discovery_filters_project_type_two_and_printable_headers() {
        let info = json!({
            "organizations": [
                {
                    "organizationId": "own-org",
                    "projects": [{"projectId": "own-proj", "projectType": 1}]
                },
                {
                    "organizationId": " team-org ",
                    "projects": [
                        {"projectId": "team-proj-1", "projectType": 2},
                        {"projectId": "team-proj-2", "projectType": "2"},
                        {"projectId": "bad\nproj", "projectType": 2}
                    ]
                }
            ]
        });
        assert_eq!(
            extract_team_projects(&info),
            vec![
                ("team-org".to_owned(), "team-proj-1".to_owned()),
                ("team-org".to_owned(), "team-proj-2".to_owned())
            ]
        );
    }
}
