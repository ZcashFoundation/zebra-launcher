//! The end of the Dashboard: This run, the timeline whose view is in
//! [`crate::components::log_insights`], and one line that counts the log's problems and opens
//! the Logs page with Problems only. The problems themselves live on the Logs page.

use leptos::prelude::*;

use crate::{
    app::Tab,
    components::log_insights::{ThisRun, problems_text},
    log_view::LogRequest,
};

use super::Dash;

/// How many events This run lists.
pub const EVENTS_SHOWN: usize = 8;

/// This run and the problems line.
#[component]
pub(super) fn ActivityRow(dash: Dash) -> impl IntoView {
    let state = dash.state;
    // The supervisor's typed events, the run's milestones and problems, and the session's.
    let events = Signal::derive(move || {
        let node = state.node();
        let kind = node.info.with(|info| info.kind);
        node.insights
            .with(|insights| insights.events(EVENTS_SHOWN, kind))
    });
    let problems = Memo::new(move |_| {
        state
            .node()
            .insights
            .with(|insights| problems_text(insights.problem_count()))
    });
    let show_problems = move |_| {
        state.log_request.set(Some(LogRequest::ProblemsOnly));
        state.tab.set(Tab::Logs);
    };

    view! {
        <ThisRun events />
        <p class="dash-problems-link">
            {move || match problems.get() {
                Some(text) => view! {
                    <span>{text}</span>
                    " · "
                    <button class="link" type="button" on:click=show_problems>"see Logs"</button>
                }
                .into_any(),
                None => view! { <span class="muted">"No warnings or errors in the log"</span> }
                    .into_any(),
            }}
        </p>
    }
}
