//! What CortexManage declares itself where the shared contracts leave it to each app: the model
//! tags it knows, its default tag, its flow, and the frame method only its frame serves.
//!
//! A tag or a flow missing on the wire decodes to empty; where this app reads one, empty means its
//! declared default here ([`DEFAULT_TAG`], [`flows::default_flow`]).

use serde::{Deserialize, Serialize};

/// The work a model is for, as this app names it. A model plugin declares its model's tags
/// (`model::ModelInfo::tags`); a request names one (`mesh.claim {tag}`), and only a model with that
/// tag takes it. A computer that does not know a tag never claims a model by it.
pub mod tags {
    /// Writing and changing code: what an empty tag means ([`super::DEFAULT_TAG`]).
    pub const CODING: &str = "coding";
    /// Everyday office work: the manager's model (Gemma by default).
    pub const OFFICE: &str = "office";
    /// The small office model, kept apart from `office` so a call for `office` always gets the
    /// same model. Claimed after `office`.
    pub const SMALL_OFFICE: &str = "smalloffice";
}

/// What an empty tag on the wire means here (the mesh's `Config::default_tag`).
pub const DEFAULT_TAG: &str = tags::CODING;

/// This app's flow (`frame::flows`): the chat flow of the category `chatflow-manage`.
pub mod flows {
    /// CortexManage's flow: a request's session.
    pub const MANAGE: &str = "manage";

    /// What a project or session with no flow on the wire takes.
    pub fn default_flow() -> String {
        MANAGE.to_owned()
    }

    /// What a project with no flows on the wire takes.
    pub fn default_flows() -> Vec<String> {
        vec![default_flow()]
    }
}

/// Methods only this app's frame serves, beside the shared `frame::methods`.
pub mod frame_methods {
    /// Retire plugins this home once took from the app (`<plugins>/<id>/.bundled`) that neither the
    /// app nor the official releases carry any longer: each is disabled now and its folder moves to
    /// `<plugins>/.retired/` at the next start; meanwhile it is no longer listed. A plugin that does
    /// not qualify is left as it is. [`super::RetireParams`] -> [`super::RetireResult`].
    pub const PLUGINS_RETIRE: &str = "frame.plugins.retire";
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct RetireParams {
    /// Plugin ids the official releases no longer carry.
    pub plugins: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct RetireResult {
    /// The plugins retired by this call (the others did not qualify or were retired before).
    pub retired: Vec<String>,
}
