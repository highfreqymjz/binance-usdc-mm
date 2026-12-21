//! Read-only observations of the installed law. A learner candidate has
//! its own identity and may never reach this writer.
use serde_json::{Value, json};

impl super::State {
    pub fn hawkes_diagnostics(&self, now_ns: u64) -> Value {
        let Some(model) = self.model.as_deref() else {
            return json!({
                "installed": false, "as_of_ns": now_ns, "model_epoch": self.model_epoch,
                "reason": "no installed model", "fault": self.model_fault,
                "unavailable": self.model_unavailable,
            });
        };
        let law = &model.market;
        let p = &law.parameters;
        let excited = p.has_excitation();
        let covariates = p.channels.iter().any(|c| c.weights.iter().skip(1).any(|&w| w != 0.));
        let channels: Vec<_> = p.channels.iter().map(|c| json!({
            "mean_lots": c.marks.mean_lots().ok(),
            "kind": c.kind, "cap": c.cap, "weights": c.weights, "mark_scale": c.mark_scale,
        })).collect();
        let digest = model.sha256();
        let live = (|| -> crate::Result<Value> {
            if now_ns < self.clock_ns { return Err("observation precedes committed cut".into()); }
            self.check_model_available()?;
            let market = self.market.as_deref().ok_or("no installed market memory")?;
            if let Some(reason) = &market.degraded { return Err(reason.clone()); }
            if &market.model_sha256 != digest.as_ref().map_err(Clone::clone)? {
                return Err("market memory belongs to a different model".into());
            }
            let memory = Self::decayed_memory(model, market, now_ns)?;
            let top = self.economic_bbo_at(now_ns)?;
            let scope = self.depth_evidence_at(now_ns, top);
            let features = self.cut_features(model, market, top, scope)?
                .ok_or("cut does not identify all baseline coordinates")?;
            let (base, rates) = crate::control::condition::intensities(law, &memory, &features)?;
            let shares: Vec<_> = rates.iter().zip(&base).map(|(&r, &b)| {
                (r > 0.).then(|| (r - b) / r)
            }).collect();
            let total: f64 = rates.iter().sum();
            let slopes: Vec<f64> = p.excitation.iter().map(|row| {
                -row.iter().zip(&memory).flat_map(|(a, h)| a.iter().zip(h).zip(&p.beta))
                    .map(|((a, h), beta)| a * h * beta).sum::<f64>()
            }).collect();
            Ok(json!({
                "rates_per_second": rates, "baseline_per_second": base,
                "excitation_share": shares,
                "no_jump_rate_slope_per_second2": slopes,
                "aggregate_excitation_share": (total > 0.).then(|| (total - base.iter().sum::<f64>()) / total),
                "features": features, "book_matches": scope.book_matches(),
                "depth_feature_cut_ns": self.book.receive_ns,
                "ticker_cut_ns": top.map(|ticker| ticker.receive_ns),
                "last_trade_receive_ns": market.last_trade_receive_ns,
            }))
        })();
        let score = law.qualification.as_ref().map(|q| json!({
            "online_log_likelihood": q.log_likelihood,
            "events": q.events, "channel_events":q.channel_events, "exposure_seconds": q.exposure_seconds, "through": q.scored_through,
        }));
        json!({
            "fair_calibration": self.market.as_deref().map(|m|m.calibration.diagnostics()),
            "placement_evidence": model.placement_evidence(),
            "excitation_change_l2_by_target":law.excitation_changes,
            "connected_ladder":p.connected_ladder(),
            "missing_operation_clocks":(["post","cancel","amend"].into_iter().enumerate()
                .filter_map(|(op,name)| model.execution.confirmation_latency.as_ref()
                    .is_none_or(|law|law.clock(op).is_empty()).then_some(name)).collect::<Vec<_>>()),
            "clock_sources":model.execution.confirmation_latency.as_ref().map(|law|law.basis),
            "service_window_source":"public_forecast",
            "missing_residence_clock":model.service_seconds().is_none(),
            "operation_sample_counts":model.execution.confirmation_latency.as_ref().map(|law|law.basis.map(|b|b.own_samples)),
            "operation_sources":model.execution.confirmation_latency.as_ref().map(|law|law.basis.map(|b|b.source)),
            "restricted_residence_seconds":model.execution.evidence.restricted_residence_seconds,
            "service_seconds":model.service_seconds(),
            "adaptive_joint": law.adaptive_joint(), "adaptive_updates": law.adaptive_updates,
            "ladder_levels": p.channels.len() / 6,
            "installed": true, "as_of_ns": now_ns, "installed_ns": self.model_since_ns,
            "model_epoch": self.model_epoch, "model_sha256": digest.ok(),
            "model_install": self.model_install, "model_cuts_verified": self.model_cuts_verified(),
            "parameters_sha256": law.parameters_sha256, "trained_through": law.trained_through,
            "control": self.control.as_ref().map(|c| json!({
                "model_sha256": c.model_sha256, "published_at_ns": c.published_at_ns,
                "valid_until_ns": c.valid_until_ns, "covers_clock": c.covers(now_ns),
            })),
            "family": "hawkes", "has_excitation": excited, "has_covariate_effect": covariates,
            "channel_count": channels.len(), "channels": channels, "feature_schema": law.features,
            "book_refresh_hz": p.book_refresh_hz, "imbalance_decay_hz":p.persistence.rate(), "mean_baseline_per_second": p.mean_baseline,
            "beta_per_second": p.beta, "excitation_target_source_decay": p.excitation,
            "prospective": score,
            "score_missing": law.qualification.is_none().then_some("installed law has no prospective score"),
            "live": live.as_ref().ok(), "live_missing": live.as_ref().err(),
        })
    }
}
