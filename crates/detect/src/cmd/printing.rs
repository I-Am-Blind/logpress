//! The report as a person reads it, and as JSON.

use super::*;

pub(super) fn print_bands(report: &Report, json: bool) -> Result<()> {
    use std::io::Write;
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    if json {
        for row in &report.bands {
            let v = serde_json::json!({
                "signal": row.signal,
                "level": format!("{:?}", row.level),
                "confidence": format!("{:?}", row.confidence),
                "visits_to_this_bucket": row.visits,
                "hour_of_week_buckets_covered": row.covered,
                "explanation": row.explanation,
                "bins": row.bins,
            });
            writeln!(out, "{v}")?;
        }
        return Ok(());
    }
    if report.bands.is_empty() {
        writeln!(out, "no signal has any history in this range")?;
        return Ok(());
    }
    for row in &report.bands {
        writeln!(out, "{}", row.signal)?;
        writeln!(out, "  {}", row.explanation)?;
        writeln!(
            out,
            "  from the {} band; {:?}, {} visit{} to that bucket, {} of 168 \
             hour-of-week buckets seen",
            match row.level {
                Level::AllTime => "all-time",
                Level::HourOfDay => "hour-of-day",
                Level::HourOfWeek => "hour-of-week",
            },
            row.confidence,
            row.visits,
            plural(u64::from(row.visits)),
            row.covered
        )?;
    }
    Ok(())
}

pub(super) fn print_report(report: &Report, limit: usize, json: bool) -> Result<()> {
    use std::io::Write;
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    let name = |id: u64| {
        report
            .names
            .get(&id)
            .cloned()
            .unwrap_or_else(|| format!("{id:016x}"))
    };
    let service = |id: u32| {
        report
            .service_names
            .get(&id)
            .cloned()
            .unwrap_or_else(|| format!("service {id}"))
    };

    if json {
        for card in &report.reduced.cards {
            writeln!(out, "{}", card_json(card, &name, &service))?;
        }
        return Ok(());
    }

    if report.reduced.cards.is_empty() {
        writeln!(
            out,
            "nothing to report: {} findings, {} suppressed",
            report.reduced.produced, report.reduced.suppressed
        )?;
        return Ok(());
    }
    writeln!(
        out,
        "{} card{} from {} finding{}, best first",
        report.reduced.cards.len().min(limit),
        if report.reduced.cards.len() == 1 {
            ""
        } else {
            "s"
        },
        report.reduced.produced,
        if report.reduced.produced == 1 {
            ""
        } else {
            "s"
        },
    )?;
    for (i, card) in report.reduced.cards.iter().take(limit).enumerate() {
        let lead = card.lead();
        writeln!(out)?;
        writeln!(
            out,
            "{}. {} in {}  (score {:.2})",
            i + 1,
            name(lead.subject),
            service(lead.service),
            card.rank.score
        )?;
        writeln!(out, "   {}", lead.evidence.sentence())?;
        writeln!(
            out,
            "   {} to {}, {} occurrence{}, subject {:016x}",
            format_time(card.first_at_nanos),
            format_time(card.last_at_nanos),
            card.occurrences,
            if card.occurrences == 1 { "" } else { "s" },
            lead.subject,
        )?;
        if let Some(after) = &card.after {
            writeln!(out, "   {}", after.sentence())?;
        }
        for member in card.members.iter().skip(1) {
            writeln!(
                out,
                "   also {} in {}: {}",
                name(member.subject),
                service(member.service),
                member.evidence.sentence()
            )?;
        }
        for term in &card.rank.terms {
            writeln!(
                out,
                "     {:<10}{:>7.2}  {}",
                term.name, term.value, term.why
            )?;
        }
    }
    Ok(())
}

pub(super) fn card_json(
    card: &Card,
    name: &impl Fn(u64) -> String,
    service: &impl Fn(u32) -> String,
) -> serde_json::Value {
    serde_json::json!({
        "headline": card.headline(service),
        "signal": name(card.lead().subject),
        "subject": format!("{:016x}", card.lead().subject),
        "kind": card.lead().kind,
        "score": card.rank.score,
        "first_at_nanos": card.first_at_nanos,
        "last_at_nanos": card.last_at_nanos,
        "occurrences": card.occurrences,
        "services": card.services.iter().map(|s| service(*s)).collect::<Vec<_>>(),
        "evidence": card.lead().evidence.sentence(),
        "after_the_nearest_change": card.after.as_ref().map(|a| a.sentence()),
        "change_kind": card.after.as_ref().map(|a| a.kind.as_str()),
        "score_terms": card.rank.terms.iter().map(|t| serde_json::json!({
            "term": t.name, "value": t.value, "why": t.why,
        })).collect::<Vec<_>>(),
        "members": card.members.iter().map(|m| serde_json::json!({
            "signal": name(m.subject),
            "kind": m.kind,
            "occurrences": m.occurrences,
            "evidence": m.evidence.sentence(),
        })).collect::<Vec<_>>(),
    })
}

pub(super) fn explain(report: &Report) -> String {
    let r = &report.reads;
    let mut extra = String::new();
    if !report.suppressions.is_empty() {
        extra.push_str(&format!(
            "\n{} suppression rule(s) in force: {}",
            report.suppressions.len(),
            report
                .suppressions
                .iter()
                .map(|(s, subj, why)| format!("service {s} subject {subj:016x} ({why})"))
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    if let Some(d) = &report.declared {
        extra.push_str(&format!(
            "\n{} declared record(s): {} invariant(s) checked {} time(s) and violated {}; \
             {} checkpoint(s) over {} request(s), {} of which stopped early; \
             {} baseline series over {} reading(s)",
            d.records,
            d.invariants,
            d.invariant_occurrences,
            d.invariant_violations,
            d.checkpoints,
            d.checkpoint_requests,
            d.requests_that_stopped_early,
            d.baseline_series,
            d.baseline_readings,
        ));
        if d.unknown_class > 0 || d.checkpoints_with_no_trace > 0 || d.outside_the_range > 0 {
            extra.push_str(&format!(
                "\n  {} record(s) under logpress.anomaly. this build cannot read, \
                 {} checkpoint(s) with no trace id and therefore in no request, \
                 {} outside the range the blocks were pruned to",
                d.unknown_class, d.checkpoints_with_no_trace, d.outside_the_range,
            ));
        }
    }
    if let Some(p) = &report.paths {
        extra.push_str(&format!(
            "\n{} distinct request path(s) over {} bucket counter(s); the ten busiest \
             are {:.1}% of requests; {} first appeared inside the window",
            p.distinct,
            p.counter_rows,
            100.0 * p.top_ten_share,
            p.first_seen_in_window,
        ));
        for (fp, lifetime, in_window) in &p.busiest {
            extra.push_str(&format!(
                "\n  {fp}  {lifetime} request(s) ever, {in_window} in this window"
            ));
        }
    }
    format!(
        "detect: {} class{} over {} to {}, trained from {}\n\
         read {} rollup row(s) from meta.db; opened {} day file(s), read {} block payload(s) \
         ({:.1} MiB), decoded {} event(s), saw {} request(s) and {} metric point(s) \
         and {} declared record(s)\n\
         baseline: coverage {}, decay {}, warm after {} visit(s)\n\
         {} row(s) had no template and are in no path\n\
         {} finding(s) -> {} card(s); {} suppressed, {} deduplicated; {:.1} ms{}",
        report.classes.len(),
        if report.classes.len() == 1 { "" } else { "es" },
        format_time(report.window.0),
        format_time(report.window.1),
        format_time(report.trained_from),
        r.rollup_rows_read,
        r.day_files_opened,
        r.block_payloads_read,
        logpress_util::fmt::as_mib(r.block_bytes_read),
        r.events_decoded,
        r.requests_seen,
        r.metric_points_seen,
        r.declared_records_seen,
        report.settings.coverage,
        report.settings.decay,
        report.settings.warm_visits,
        r.untemplated_rows_skipped,
        report.reduced.produced,
        report.reduced.cards.len(),
        report.reduced.suppressed,
        report.reduced.deduplicated,
        report.elapsed_ms,
        extra,
    )
}
