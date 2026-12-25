//! ContextStudio: video, images, sound and music made from one plain request by
//! ContextStream Create's producer, which knows the team (its brand kit, docs, decisions and
//! connected products). Nobody picks a model: the producer plans the pieces.
//!
//! One tool, `studio`, listed only for a caller Create offers one-prompt making to (see
//! [`gate`]). Its actions follow the web studio (contextstudio `packages/web/src/lib/make.ts`):
//!
//! - `plan`: a prompt, the agent's own context and any images, to a plan with one price
//!   (`POST /create/quotes`, kind make). Spends nothing. Brand work can be asked for by name
//!   (`form`, with `sizes` or a `voice`; see [`forms`]).
//! - `make`: the person's go-ahead for a plan, then the making (`POST /create/jobs`). The
//!   go-ahead is asked of the person through MCP elicitation when the client can ask them:
//!   live, for at most [`peer::LIVE_QUESTION_MAX`], or through the call's result (a stateless
//!   call). Otherwise `accepted_price_credits` must be at or above the plan's price; on a
//!   stateless call a covering `accepted_price_credits` is taken at once and no question is
//!   sent, since a client that never shows it would hold the call until it gave up.
//! - `status`: where each piece stands, waiting for change and reporting progress
//!   (`notifications/progress`) while it waits when the call carried a progress token.
//! - `result`: made images inline, video and sound as signed links, and each placard; brand
//!   work's files (each size, the set ZIP, a print PDF, the web and broadcast masters, stems)
//!   as signed links, with its alt text, caption and checks.
//! - `revise`: a plan from a made image or sound (`from`: a variation, a revision or a
//!   resize), or for another like a made film, with a change.
//! - `stop`, `library`, `brand`, `products`.
//! - Email, where Create offers it (`email`): `email_audiences`, `email_draft`,
//!   `email_campaigns`, `email_test`, `email_send` (only with the person's go),
//!   `email_cancel`, `email_report`, `email_preview`, `email_revise`, `email_duplicate`,
//!   `email_contacts`, `email_unsubscribes` (a remove only with the person's go). Erasing a
//!   contact can't be undone, so it runs only through `delete`
//!   (`studio.email_contact_erase`, `destructive::SEPARATED_ACTIONS`).
//! - Email sequences, where the API offers them (`email_sequences`): read only.

pub(crate) mod api;
mod email;
mod email_sequences;
pub(crate) mod forms;
pub(crate) mod gate;
pub(crate) mod words;

use async_trait::async_trait;
use mcp_client::studio::OutputBytes;
use mcp_client::ContextStreamClient;
use mcp_session::SessionManager;
use mcp_types::{
    tool::{ContentItem, ToolAnnotations, ToolCategory, ToolMetadata, ToolResult},
    Error, Result,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

use crate::peer::{self, Elicited};

/// What a rehearsal's make says, plainly.
pub(crate) const REHEARSAL_NOTE: &str = "This is a rehearsal: Create makes it on its staging engine with a placeholder image, and it is charged 0 credits.";

/// What status and result say of a rehearsal's making: it holds nothing, and its placeholders aren't kept. Without it a
/// rehearsal read as 0 charged but its quote "held", and its pieces as "Deleted".
pub(crate) const REHEARSAL_DONE: &str = "This making is a rehearsal: Create makes placeholders on its staging engine, holds nothing and charges 0 credits. A rehearsal's placeholders aren't kept, so no files come back.";

/// The header a connection sends to make the studio's makes rehearsals (ConfigOverride::studio_rehearsal).
pub const REHEARSAL_HEADER: &str = "x-contextstream-studio-rehearsal";
/// The same switch for a local binary, from its environment.
pub const REHEARSAL_ENV: &str = "CONTEXTSTREAM_STUDIO_REHEARSAL";

/// Whether this connection's makes are rehearsals: its header when it sent one, else the local
/// binary's environment. Off unless one of them says on.
pub(crate) fn rehearsal_on(header: Option<bool>, env: Option<&str>) -> bool {
    header.unwrap_or_else(|| {
        env.is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
    })
}

fn rehearsing() -> bool {
    rehearsal_on(
        mcp_client::get_task_config_override().and_then(|config| config.studio_rehearsal),
        std::env::var(REHEARSAL_ENV).ok().as_deref(),
    )
}
use crate::registry::ToolHandler;
use crate::schema::SchemaBuilder;

use api::{refusal, unreachable, Create, Subject};
pub use gate::StudioGate;
use words::{
    beat_lines, clip, credits, film_phase_words, headline, is_explainer, is_rehearsal, job_ended,
    making_problem, piece_facts, piece_progress, quote_problem, recording_line,
    recording_questions, sentence, stage_words, PieceState,
};

/// The tool's name.
pub const TOOL_NAME: &str = "studio";

const VALID_ACTIONS: &[&str] = &[
    "plan",
    "make",
    "status",
    "result",
    "revise",
    "stop",
    "library",
    "brand",
    "products",
    "voices",
    "email_audiences",
    "email_draft",
    "email_campaigns",
    "email_test",
    "email_send",
    "email_cancel",
    "email_report",
    "email_preview",
    "email_revise",
    "email_duplicate",
    "email_contacts",
    "email_unsubscribes",
    "email_segments",
    "email_recipients",
    "email_diagnostics",
    "email_templates",
    "email_ab",
    "email_pause",
    "email_resume",
    "email_connection",
    "email_sequences",
];

/// The longest prompt Create takes.
const MAX_PROMPT_CHARS: usize = 4000;
/// The agent's notes, as Create bounds them (contextstream `make::agent_context_items`).
const MAX_NOTES: usize = 4;
const MAX_NOTE_CHARS: usize = 6000;
const MAX_NOTES_CHARS: usize = 12000;
const MAX_NOTE_TITLE_CHARS: usize = 100;
/// The most images one making reads.
const MAX_ATTACHMENTS: usize = 8;
const MAX_ATTACHMENT_BYTES: u64 = 20 * 1024 * 1024;

/// How long `plan` waits for the producer's plan by default, and at most. Every wait stays
/// under two minutes: Claude Code moves a tool call that runs longer to the background.
const PLAN_WAIT_DEFAULT: u64 = 90;
const PLAN_WAIT_MAX: u64 = 100;
/// How long `status` waits for change by default, and at most.
const STATUS_WAIT_DEFAULT: u64 = 50;
const STATUS_WAIT_MAX: u64 = 100;
/// The longest any wait lasts on the hosted gateway, whose edge ends a tool call at 60 s.
const HOSTED_WAIT_MAX: u64 = 45;
/// How often a running making or a planning quote is read.
const POLL_EVERY: Duration = Duration::from_secs(5);
/// How long the person has to answer a question asked live (the price, a send, an
/// unsuppress): less than any client gives the whole call, so an unanswered question still
/// comes back as an answer the agent can act on.
const ELICIT_TIMEOUT: Duration = peer::LIVE_QUESTION_MAX;
/// The largest made image shown inline; a larger one is linked.
const INLINE_IMAGE_MAX_BYTES: usize = 2_500_000;
const LIBRARY_LIMIT_DEFAULT: i64 = 10;
const LIBRARY_LIMIT_MAX: i64 = 50;

/// How long a listing waits for the catalog before leaving the tool out.
pub const LISTING_BUDGET: Duration = Duration::from_millis(2500);

const DESCRIPTION: &str = "ContextStudio makes films and product explainers from a plain request using the team's brand and knowledge.\n\nBrand images (social sets in each network's size, ad sets, hero and product shots, posters and flyers with print PDFs, email headers, brand graphics) and brand sounds (sonic logos, music beds, loops, effect packs, voice-overs, podcast intros and outros) take a form, sizes or voice.\n\nPlan for free, show the price, then make with accepted_price_credits after the person agrees. Use status and result for files with alt text and captions. Revise for a variation, revision or resize. Also stop, library, brand, products and voices.\n\nEmail uses the team's Resend where offered. With no campaign_id, only email_revise, email_preview and email_test use the newest draft. Manage audiences, contacts, segments, templates and A/B subjects. Review imports and each send's reach, sender and time. Imports, sends, resumes and suppression removal need the person's go. Read reports, webhook diagnostics and connection status.";

/// The complete reference, served by `help(action="reference")`; see
/// [`crate::schema::with_reference_topic`]. A connection that lists only
/// `studio` has no `help`: its listing carries it ([`action_with_manual`]).
pub(crate) const TOOL_REFERENCE: &str = "ContextStudio makes finished pieces (films, product explainers filmed from the team's connected product, brand images, brand sounds, music) from a plain request, in the team's brand. Never choose a model: describe what is needed and who it is for. For brand work, name its form for an exact plan.\n\nBrand images: social-set (one post in each network's size), ad-set, hero, product-shot, email-header, brand-graphic, and poster and flyer (printed sheets with a print-ready PDF). An image is made once, as one idea, and delivered in each of its sizes (at most 6; the first is the master shape) as PNG, JPG and WebP with a ZIP of the set, with alt text and a caption, and checked (type inside each network's safe area, contrast, the mark).\nBrand sounds: sonic-logo, music-bed, loop, sfx-pack, voice-over, podcast-intro, podcast-outro. A sound comes as WAV and MP3 at -16 LUFS for the web, a -23 LUFS broadcast master and its stems (a pack: each sound, and a ZIP), with loudness checks.\n\nActions:\n- plan: prompt (plain words, at most 4000 characters). form: brand work by name (optional). sizes: image size ids for an image form other than poster or flyer (default: the form's own). voice: one of the picked voices by name or key (e.g. Josh; `voices` lists them), or any other voice by its exact id. It is for any piece that speaks (a film, an explainer, a voice-over, a podcast intro or outro), and the plan locks it: every piece that speaks is said in it, shown as \"Voice: Josh - Conversational Agent (locked)\". A name that is not one of the picked voices is not planned: the answer lists them, so ask the person which. Voices are never searched for by name. context: what you know that the workspace may not (the change you just made, release notes, the doc you have open), as [{title, text}] or one string; at most 4 notes, 6000 characters each. attachments: images [{path (a local PNG, JPEG or WebP; stdio only) or content_id, role: subject|product|style|logo}]. Returns the plan: each piece with its sizes, files and voice, why, one price (up to N credits, likely about M), the balance, plan_id. Spends nothing. plan_id alone reads a plan again. wait_seconds (default 90, up to 100).\n- make: plan_id, accepted_price_credits. Show the person the plan and its price first; once they agree, pass accepted_price_credits (the price they accepted, at least the plan's). A client that shows its person a form in the middle of the call still asks them, for at most 45 seconds: their no wins, and with no answer the accepted price counts. Elsewhere the plan is then made at once, unless the connection takes only the person's own yes or holds a spend ceiling below the price. Without accepted_price_credits nothing is made unless the client asks them and they say yes, and a client that never shows the question can hold the call until it times out: always pass it once they agreed. Returns make_id.\n- status: make_id (default: the latest making), wait_seconds (default 50, up to 100). Each piece's state, with progress reported while it waits; call again until it has ended. studio_url opens the making in the studio at ctxproduct.com, in its own team, where the person watches and shares it: give it to them once it has made something.\n- result: make_id, piece (index or id, optional). Images inline, video and sound as signed links (valid about 15 minutes), each piece's placard (with the voice it was said in, by name and id). Brand work: each file as its own signed link (each size's PNG, the set ZIP or the print PDF; the web MP3, the broadcast WAV, the stems or the pack's ZIP; up to 12 a piece), its alt text and caption (use them when posting it), and any check that didn't pass. studio_url: where the person watches and shares it.\n- revise: make_id, piece, mode, change, sizes, voice. From a made image or sound: mode variation (more like it; change optional), revision (it, changed as change says) or resize (an image in new sizes: pass sizes; not a poster or flyer). Default: revision with a change, resize with only sizes, else variation. A made film: another like it, with the change. A piece that wasn't made: that piece again. For a film or an unmade piece, the new plan reuses the original piece's locked voice unless you pass voice. Make the new plan like any plan.\n- stop: make_id. Stops a making; the hold is released and nothing undelivered is charged.\n- library: recent makings here, newest first (limit, at most 50), each with its studio_url.\n- brand: the workspace's brand kit, which everything is made from.\n- products: connected products and their maps; ask plan for an explainer of something in one, and it is filmed from the real product.\n- voices: query (a name, accent or style; optional), limit. The picked voices plan and revise take, by key or id. Any other voice is taken only by its exact id. Spends nothing.\n\nEmail (offered where Create's catalog has email; the team sends through its own Resend account):\n- email_audiences: operation list (default) shows live purposes, counts, segments and send readiness. create takes name, purpose test|production and optional description. update takes audience_id and changed fields.\nErasure requires confirmation through delete: studio.email_contact_erase (email), studio.email_audience_erase (audience_id), studio.email_segment_erase (segment_id), studio.email_template_erase (template_id). On the studio-only connector use the email page.\n- email_draft: prompt: the person's request in their own words (\"announce our winter sale to customers\"), plus only facts they stated. The studio researches the draft itself (what shipped and when, the brand kit, the founder's voice): don't search or write a brief, feature list or copy for it first. audience_id or segment_id only when the person named one; when the draft has no audience, ask the person which. Writes a draft campaign in the brand: campaign_id, subject and preheader with alternatives, an outline, who it goes to, a studio link. Sends nothing; free.\n- email_campaigns: campaigns and where each stands (status: draft|scheduled|testing|sending|paused|sent|cancelled|failed; limit).\n- email_test: campaign_id (optional, defaults to the newest draft), to (optional: the person's own address, the default, or delivered@resend.dev, bounced@resend.dev, complained@resend.dev), variant (an A/B subject, optional). Subject marked [Test].\n- email_send: campaign_id, send_at (now or local time), time_zone (IANA for local time). Show the target, purpose, count, sender, time and warnings. On the person's go, repeat with the arguments in confirm_with. A live client asks first.\n- email_cancel: campaign_id. Unschedules a scheduled campaign, or stops one that is sending, testing or paused.\n- email_report: campaign_id for its report (delivered, opened, clicked, bounces, complaints, unsubscribes, top links); without it, the workspace's trends (days, default 30).\n- email_preview: campaign_id (optional, defaults to the newest draft), variant (an A/B subject: 0 A, 1 B, 2 C; optional). A link to share that shows the email in Gmail, Outlook and Apple Mail mockups on desktop, tablet and phone, light and dark, images on or off (it expires; the studio turns it off), plus the inbox line (from, subject, preheader), who it goes to and what to check.\n- email_revise: campaign_id (optional, defaults to the newest draft). Pass change (plain words: \"shorter subject\", \"add a button to https://acme.com/pricing\"), subject, preheader, or a combination. The studio rewrites first, then sets any explicit subject or preheader. Drafts only. Returns the new revision, what changed and the outline.\n- email_duplicate: campaign_id. A draft copy to change and send again.\n- email_contacts: list by query, audience_id or status. add takes contacts, consent_source and consent_note. update by email or contact_id with first_name, last_name, tags, add_to or remove_from. import_preview takes csv or local csv_path, audience_id, consent_source, consent_note and optional tags. import takes the same file and the arguments in confirm_with after the person approves the eligible count. unsubscribe takes email.\n- email_segments: list (optional audience_id), preview or create (audience_id, rules, name for create), update (segment_id, name or rules). Preview returns counts and a sample. Rules use match all|any and conditions with field, op, value and optional key.\n- email_recipients: campaign_id. Live eligible count, target, exclusions by reason and sample addresses.\n- email_unsubscribes: list (query, reason, campaign_id, days, limit), add (contacts or email, note), report (days, campaign_id) for opt-outs, bounces, complaints, feedback and webhook reliability, or remove by email. A bounce or manual removal can use the address and row ID in confirm_with. Every other reason requires a personal yes through a client that asks or removal in the studio.\n- email_templates: list, get (template_id), save (campaign_id, name, optional description), use (template_id, optional name, audience_id, segment_id) to start a draft, or update (template_id, name or description).\n- email_ab: campaign_id. Show, set or clear a draft's subject test. set takes subjects (2–3, A first), split (10–50 percent), decide_after (1–72 hours) and metric (opens or clicks).\n- email_pause: campaign_id. Pause delivery and show sent and remaining counts.\n- email_resume: campaign_id. Review the sender, audience or segment and how many still wait, then repeat with the arguments in confirm_with after the person's go.\n- email_connection: show the sender, domains, webhook and missing settings, or refresh to check Resend again. Connect in the studio.\n- email_diagnostics: Webhook registration, events by type, last event, signature failures and delivery verdict over days (1–30, default 7). Opt-outs use ContextStream's unsubscribe link. Opens, bounces and complaints depend on the webhook.\n\nEmail sequences (emails on delays, started for a person by a trigger and ended by an exit; read only, and only where ContextStream offers them to the account):\n- email_sequences: without sequence_id, the sequences, each with where it stands and its totals. With sequence_id: its people, its emails in order with their numbers all time and within days (default 30, 1 to 365), and why sends were skipped. With sequence_id and step (the email's number, 1 is the first): that email's text as it is sent. It never drafts, publishes, pauses or sends, and names no recipient.\n\nResend is connected in the studio (https://ctxproduct.com/studio/email/settings), never through this tool: never ask for or pass an API key.";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StudioInput {
    pub action: String,
    pub prompt: Option<String>,
    pub context: Option<Value>,
    pub attachments: Option<Value>,
    pub plan_id: Option<String>,
    pub make_id: Option<String>,
    pub accepted_price_credits: Option<i64>,
    pub piece: Option<Value>,
    pub change: Option<String>,
    pub wait_seconds: Option<u64>,
    pub limit: Option<i64>,
    /// result: signed download links, only when the person asks for them (default: none).
    pub links: Option<bool>,
    pub workspace_id: Option<String>,
    pub project_id: Option<String>,
    // Brand work (forms.rs).
    pub form: Option<String>,
    pub sizes: Option<Value>,
    pub voice: Option<String>,
    pub mode: Option<String>,
    // Email (email.rs).
    pub campaign_id: Option<String>,
    /// email_sequences: the sequence, and the email's number in it.
    pub sequence_id: Option<String>,
    pub step: Option<i64>,
    pub audience_id: Option<String>,
    pub segment_id: Option<String>,
    pub send_at: Option<String>,
    pub time_zone: Option<String>,
    pub confirm_recipients: Option<i64>,
    pub confirm_review: Option<String>,
    pub to: Option<Value>,
    pub status: Option<String>,
    pub days: Option<i64>,
    pub variant: Option<i64>,
    pub subject: Option<String>,
    pub preheader: Option<String>,
    pub operation: Option<String>,
    pub email: Option<String>,
    pub contacts: Option<Value>,
    pub consent_source: Option<String>,
    pub consent_note: Option<String>,
    pub query: Option<String>,
    pub reason: Option<String>,
    pub note: Option<String>,
    pub confirm_email: Option<String>,
    pub confirm_suppression_id: Option<String>,
    /// email_audiences create and update: what it is called, what it is for.
    pub name: Option<String>,
    pub purpose: Option<String>,
    pub description: Option<String>,
    /// email_contacts update: whose contact, and what changes.
    pub contact_id: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub tags: Option<Value>,
    pub add_to: Option<Value>,
    pub remove_from: Option<Value>,
    /// email_contacts import_preview and import: the file, and the eligible count agreed to.
    pub csv: Option<String>,
    pub csv_path: Option<String>,
    pub confirm_rows: Option<i64>,
    /// email_segments: who of an audience a segment picks out.
    pub rules: Option<Value>,
    /// email_templates, and email_ab set: the subjects tried and how the winner is picked.
    pub template_id: Option<String>,
    pub subjects: Option<Value>,
    pub split: Option<i64>,
    pub decide_after: Option<i64>,
    pub metric: Option<String>,
    /// email_resume: how many still wait, as the person agreed to.
    pub confirm_remaining: Option<i64>,
}

/// The project each plan was made in, so `make` sends the same one (Create checks it).
fn planned_projects() -> &'static Mutex<HashMap<Uuid, Option<Uuid>>> {
    static PLANNED: OnceLock<Mutex<HashMap<Uuid, Option<Uuid>>>> = OnceLock::new();
    PLANNED.get_or_init(|| Mutex::new(HashMap::new()))
}

fn remember_project(quote_id: Uuid, project_id: Option<Uuid>) {
    let mut planned = planned_projects().lock().unwrap_or_else(|e| e.into_inner());
    if planned.len() >= 1024 {
        planned.clear();
    }
    planned.insert(quote_id, project_id);
}

fn planned_project(quote_id: Uuid) -> Option<Option<Uuid>> {
    planned_projects()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&quote_id)
        .copied()
}

pub struct StudioTool {
    client: ContextStreamClient,
    session: Arc<SessionManager>,
    gate: Arc<StudioGate>,
}

impl StudioTool {
    pub fn new(
        client: ContextStreamClient,
        session: Arc<SessionManager>,
        gate: Arc<StudioGate>,
    ) -> Self {
        Self {
            client,
            session,
            gate,
        }
    }

    fn create(&self) -> Create<'_> {
        Create {
            client: &self.client,
        }
    }

    async fn scope(&self, input: &StudioInput) -> Result<(Uuid, Option<Uuid>)> {
        let scope = crate::domains::scope::resolve_read_scope(
            &self.client,
            &self.session,
            input.workspace_id.as_deref(),
            input.project_id.as_deref(),
        )
        .await?;
        match scope.workspace_id {
            Some(workspace_id) => Ok((workspace_id, scope.project_id)),
            None => Ok((self.only_workspace().await?, None)),
        }
    }

    /// With no workspace in the session (a connector with no folder): the person's only
    /// workspace, or the list to choose from.
    async fn only_workspace(&self) -> Result<Uuid> {
        let answer = self
            .client
            .studio_call("GET", "/workspaces", None, None, api::CALL_TIMEOUT)
            .await
            .map_err(unreachable)?;
        let list = answer
            .data
            .get("items")
            .or_else(|| answer.data.get("workspaces"))
            .unwrap_or(&answer.data)
            .as_array()
            .cloned()
            .unwrap_or_default();
        let named: Vec<(String, String)> = list
            .iter()
            .filter_map(|w| {
                Some((
                    w.get("id")?.as_str()?.to_string(),
                    w.get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                ))
            })
            .collect();
        match named.as_slice() {
            [(id, _)] => parse_id(id, "workspace_id"),
            [] => Err(Error::Validation(
                "No workspace: run init for this folder, or pass workspace_id".to_string(),
            )),
            many => Err(Error::Validation(format!(
                "Which workspace? Pass workspace_id: {}",
                many.iter()
                    .take(10)
                    .map(|(id, name)| format!("{name} ({id})"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    /// A wait of `asked` seconds, at most `max`, and at most [`HOSTED_WAIT_MAX`] on the
    /// hosted gateway.
    async fn wait(&self, asked: u64, max: u64) -> Duration {
        let max = if self.client.config().await.is_http_transport {
            max.min(HOSTED_WAIT_MAX)
        } else {
            max
        };
        Duration::from_secs(asked.min(max))
    }

    /// Record what an answer says of the offer, so the listing follows a pilot change.
    async fn note_offer(&self, status: u16) {
        let offer = match status {
            403 => gate::Offer::NotOffered,
            200..=299 => gate::Offer::Offered,
            _ => return,
        };
        if let Some(identity) = crate::domains::slipstream::caller_identity(&self.client).await {
            self.gate.record(&identity, offer);
        }
    }

    // ------------------------------------------------------------------------------------
    // plan
    // ------------------------------------------------------------------------------------

    async fn plan(&self, input: &StudioInput) -> Result<ToolResult> {
        // Brand work asked for by name is checked before anything is sent.
        let form = forms::parse_form(input.form.as_deref())?;
        let sizes = forms::parse_sizes(input.sizes.as_ref())?;
        let voice = forms::parse_voice(input.voice.as_deref())?;
        forms::check_together(form, &sizes, voice.as_deref())?;
        let (workspace_id, project_id) = self.scope(input).await?;
        let wait = self
            .wait(
                input.wait_seconds.unwrap_or(PLAN_WAIT_DEFAULT),
                PLAN_WAIT_MAX,
            )
            .await;
        let prompt = input
            .prompt
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty());
        if prompt.is_none() {
            if let Some(plan_id) = input.plan_id.as_deref() {
                let quote_id = parse_id(plan_id, "plan_id")?;
                return self.wait_for_plan(workspace_id, quote_id, wait, &[]).await;
            }
            return Err(Error::Validation(
                "prompt is required for plan: say in plain words what is needed and who it is for (or pass plan_id to read a plan again)".to_string(),
            ));
        }
        let prompt = prompt.unwrap_or_default();
        if prompt.chars().count() > MAX_PROMPT_CHARS {
            return Err(Error::Validation(format!(
                "The prompt can be up to {MAX_PROMPT_CHARS} characters; put the rest in context."
            )));
        }
        let (notes, mut said) = notes_from(input.context.as_ref())?;
        let references = self
            .references(workspace_id, project_id, input.attachments.as_ref())
            .await?;
        let mut request = json!({ "kind": "make", "prompt": prompt });
        if !references.is_empty() {
            request["references"] = json!(references);
        }
        forms::ask(&mut request, form, &sizes, voice.as_deref());
        self.ask_for_plan(workspace_id, project_id, &request, &notes, wait, &mut said)
            .await
    }

    async fn ask_for_plan(
        &self,
        workspace_id: Uuid,
        project_id: Option<Uuid>,
        request: &Value,
        notes: &[Value],
        wait: Duration,
        said: &mut Vec<String>,
    ) -> Result<ToolResult> {
        let answer = self
            .create()
            .quote(workspace_id, project_id, request, notes)
            .await
            .map_err(unreachable)?;
        self.note_offer(answer.status).await;
        if !answer.is_success() {
            return Ok(ToolResult::error(format!(
                "Not planned: {}",
                refusal(&answer, Subject::Plan)
            )));
        }
        let quote_id = answer
            .data
            .get("id")
            .and_then(Value::as_str)
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or_else(|| Error::Tool("Create's plan had no id".to_string()))?;
        remember_project(quote_id, project_id);
        if !notes.is_empty() {
            said.push(format!(
                "Your context went to the producer as {} note{}.",
                notes.len(),
                if notes.len() == 1 { "" } else { "s" }
            ));
        }
        let quote = answer.data;
        if quote.get("status").and_then(Value::as_str) != Some("planning") {
            return Ok(self.plan_result(workspace_id, quote_id, &quote, said).await);
        }
        self.wait_for_plan(workspace_id, quote_id, wait, said).await
    }

    /// Read a plan until it is ready, failed or `wait` is up.
    async fn wait_for_plan(
        &self,
        workspace_id: Uuid,
        quote_id: Uuid,
        wait: Duration,
        said: &[String],
    ) -> Result<ToolResult> {
        let started = Instant::now();
        let peer = peer::current();
        let mut ticks = 0.0;
        loop {
            let answer = self
                .create()
                .read_quote(workspace_id, quote_id)
                .await
                .map_err(unreachable)?;
            if !answer.is_success() {
                return Ok(ToolResult::error(format!(
                    "The plan couldn't be read: {}",
                    refusal(&answer, Subject::Plan)
                )));
            }
            let quote = answer.data;
            let planning = quote.get("status").and_then(Value::as_str) == Some("planning");
            if !planning || started.elapsed() >= wait {
                return Ok(self.plan_result(workspace_id, quote_id, &quote, said).await);
            }
            if let Some(peer) = &peer {
                ticks += 1.0;
                let read = quote
                    .pointer("/read/context")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                let message = if read > 0 {
                    format!("Planning from {read} things the team knows")
                } else {
                    "Planning: reading what the team knows".to_string()
                };
                peer.progress(ticks, None, Some(&message)).await;
            }
            let pause = Duration::from_secs(
                quote
                    .get("retryAfterSec")
                    .and_then(Value::as_u64)
                    .unwrap_or(5)
                    .clamp(2, 15),
            );
            let left = wait.saturating_sub(started.elapsed());
            tokio::time::sleep(pause.min(left.max(Duration::from_millis(200)))).await;
        }
    }

    async fn plan_result(
        &self,
        workspace_id: Uuid,
        quote_id: Uuid,
        quote: &Value,
        said: &[String],
    ) -> ToolResult {
        let status = quote.get("status").and_then(Value::as_str).unwrap_or("");
        let mut lines: Vec<String> = Vec::new();
        let mut structured = json!({
            "plan_id": quote_id,
            "status": status,
            "workspace_id": workspace_id,
            "expires_at": quote.get("expiresAt"),
        });
        match status {
            "planning" => {
                lines.push("Still planning: the producer is reading what the team knows and choosing the pieces.".to_string());
                lines.push(format!(
                    "Read it again with plan and plan_id {quote_id} (it usually takes under two minutes)."
                ));
                structured["follow_up"] =
                    json!({"action": "plan", "plan_id": quote_id, "wait_seconds": 90});
            }
            "failed" => {
                let code = quote.pointer("/error/code").and_then(Value::as_str);
                lines.push(format!("Not planned: {}", quote_problem(code)));
                structured["error"] = quote.get("error").cloned().unwrap_or(Value::Null);
                let mut result = ToolResult::with_structured(lines.join("\n"), structured);
                result.is_error = true;
                return result;
            }
            _ => {
                let plan = quote.get("plan").cloned().unwrap_or(Value::Null);
                let price = quote.get("credits").and_then(Value::as_i64);
                let likely = quote.get("estimatedCredits").and_then(Value::as_i64);
                let balance = self.create().balance().await;
                if let Some(understanding) =
                    sentence(plan.get("understanding").and_then(Value::as_str))
                {
                    lines.push(format!("The producer's plan: {understanding}"));
                }
                let pieces = plan
                    .get("pieces")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                // What a recorded explainer still asks before it can be made.
                let mut asked: Vec<String> = Vec::new();
                // The voice the making is locked to, when one was asked for.
                if let Some(voice) = forms::voice_words(plan.get("voice"), false) {
                    let speaking = pieces.iter().any(|piece| piece.get("voice").is_some());
                    lines.push(if speaking {
                        format!("Voice: {voice}. Every piece that speaks is said in it.")
                    } else {
                        format!("Voice: {voice}. Nothing in this plan speaks, so it isn't used.")
                    });
                    structured["voice"] = plan.get("voice").cloned().unwrap_or(Value::Null);
                }
                lines.push(String::new());
                for (at, piece) in pieces.iter().enumerate() {
                    lines.push(format!(
                        "{}. {} ({}){}",
                        at + 1,
                        piece
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or("A piece"),
                        piece_facts(piece),
                        if piece.get("asked").and_then(Value::as_bool) == Some(false) {
                            ", suggested"
                        } else {
                            ""
                        }
                    ));
                    lines.extend(forms::plan_lines(piece));
                    if let Some(why) = sentence(piece.get("why").and_then(Value::as_str)) {
                        lines.push(format!("   Why: {why}"));
                    }
                    if is_explainer(piece) {
                        if let Some(line) = piece.get("film").and_then(recording_line) {
                            // A recorded explainer: recorded from real sessions on a fresh machine, never drawn.
                            lines.push(format!("   {}", sentence(Some(&line)).unwrap_or(line)));
                            let questions = piece
                                .get("film")
                                .map(recording_questions)
                                .unwrap_or_default();
                            if !questions.is_empty() {
                                lines.push(format!(
                                    "   Before it can be recorded: {}",
                                    questions.join(" ")
                                ));
                                asked.extend(questions);
                            }
                        } else if let Some(film) = piece.get("film") {
                            let product = film
                                .pointer("/product/name")
                                .and_then(Value::as_str)
                                .unwrap_or("the connected product");
                            lines.push(format!("   Filmed from {product}."));
                            if let Some(reframed) =
                                sentence(film.get("reframed").and_then(Value::as_str))
                            {
                                lines.push(format!("   Shown instead: {reframed}"));
                            }
                        }
                    }
                }
                if !asked.is_empty() {
                    lines.push(String::new());
                    lines.push(
                        "It can't be made until these are answered: answer them from what you know, or ask the person, then plan again with the answers as context."
                            .to_string(),
                    );
                    structured["questions"] = json!(asked);
                }
                if let Some(reason) = plan.pointer("/needsProduct/reason").and_then(Value::as_str) {
                    lines.push(String::new());
                    lines.push(format!(
                        "To film the team's own product, connect it in ContextStudio first: {}",
                        sentence(Some(reason)).unwrap_or_default()
                    ));
                }
                lines.push(String::new());
                let price_line = match (price, likely) {
                    (Some(price), Some(likely)) if likely < price => format!(
                        "Price: up to {} credits, likely about {}. Only what is spent is charged.",
                        credits(price),
                        credits(likely)
                    ),
                    (Some(price), _) => format!("Price: up to {} credits.", credits(price)),
                    _ => "Price: not known yet.".to_string(),
                };
                lines.push(price_line);
                if let Some(balance) = balance {
                    lines.push(format!("Balance: {} credits.", credits(balance)));
                    if price.is_some_and(|price| balance < price) {
                        lines.push(
                            "The balance is below this plan's price: add credits before making it."
                                .to_string(),
                        );
                    }
                }
                let read = read_lines(quote.get("read"), 6);
                if !read.is_empty() {
                    lines.push(String::new());
                    lines.push("What it read:".to_string());
                    lines.extend(read);
                }
                lines.push(String::new());
                lines.push(format!(
                    "Nothing is made until the person agrees. Show them the plan and its price; once they agree: make with plan_id {quote_id}{}.",
                    price.map_or(String::new(), |p| format!(
                        " and accepted_price_credits {p}"
                    ))
                ));
                structured["understanding"] =
                    plan.get("understanding").cloned().unwrap_or(Value::Null);
                structured["pieces"] = json!(pieces
                    .iter()
                    .map(|piece| {
                        let mut piece = piece.clone();
                        let delivery = forms::plan_delivery(&piece);
                        if let (Some(delivery), Some(map)) = (delivery, piece.as_object_mut()) {
                            map.insert("delivery".to_string(), delivery);
                        }
                        piece
                    })
                    .collect::<Vec<_>>());
                structured["needs_product"] =
                    plan.get("needsProduct").cloned().unwrap_or(Value::Null);
                structured["price_credits"] = json!(price);
                structured["likely_credits"] = json!(likely);
                structured["balance_credits"] = json!(balance);
                structured["read"] = quote.get("read").cloned().unwrap_or(Value::Null);
                structured["next"] = json!({
                    "action": "make",
                    "plan_id": quote_id,
                    "accepted_price_credits": price,
                });
            }
        }
        if !said.is_empty() {
            lines.push(String::new());
            lines.extend(said.iter().cloned());
            structured["notes"] = json!(said);
        }
        ToolResult::with_structured(lines.join("\n"), structured)
    }

    /// The images a plan reads: content ids as they are, local files uploaded first.
    async fn references(
        &self,
        workspace_id: Uuid,
        project_id: Option<Uuid>,
        attachments: Option<&Value>,
    ) -> Result<Vec<Value>> {
        let list: Vec<Value> = match attachments {
            None | Some(Value::Null) => return Ok(Vec::new()),
            Some(Value::Array(items)) => items.clone(),
            Some(single) => vec![single.clone()],
        };
        if list.len() > MAX_ATTACHMENTS {
            return Err(Error::Validation(format!(
                "Attach up to {MAX_ATTACHMENTS} images."
            )));
        }
        let mut references = Vec::with_capacity(list.len());
        for item in list {
            let (path, content_id, role) = match &item {
                Value::String(text) => match Uuid::parse_str(text.trim()) {
                    Ok(id) => (None, Some(id), None),
                    Err(_) => (Some(text.trim().to_string()), None, None),
                },
                Value::Object(map) => (
                    map.get("path")
                        .and_then(Value::as_str)
                        .map(|p| p.trim().to_string()),
                    map.get("content_id")
                        .or_else(|| map.get("contentId"))
                        .and_then(Value::as_str)
                        .map(|id| parse_id(id, "content_id"))
                        .transpose()?,
                    map.get("role")
                        .and_then(Value::as_str)
                        .map(|r| r.trim().to_lowercase()),
                ),
                _ => {
                    return Err(Error::Validation(
                        "Each attachment is {path or content_id, role}".to_string(),
                    ))
                }
            };
            if let Some(role) = &role {
                if !matches!(role.as_str(), "subject" | "product" | "style" | "logo") {
                    return Err(Error::Validation(format!(
                        "Unknown role {role}: use subject, product, style or logo."
                    )));
                }
            }
            let content_id = match (content_id, path) {
                (Some(id), _) => id,
                (None, Some(path)) => self.upload(workspace_id, project_id, &path).await?,
                (None, None) => {
                    return Err(Error::Validation(
                        "Each attachment needs a path or a content_id".to_string(),
                    ))
                }
            };
            references.push(json!({
                "contentId": content_id,
                "role": role.unwrap_or_else(|| "subject".to_string()),
            }));
        }
        Ok(references)
    }

    async fn upload(
        &self,
        workspace_id: Uuid,
        project_id: Option<Uuid>,
        path: &str,
    ) -> Result<Uuid> {
        let config = self.client.config().await;
        if config.is_http_transport || mcp_client::client::local_files_denied() {
            return Err(Error::Validation(
                "Local files can't be read here: attach images by content_id".to_string(),
            ));
        }
        let path = std::path::Path::new(path);
        let mime_type = match path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("png") => "image/png",
            Some("jpg" | "jpeg") => "image/jpeg",
            Some("webp") => "image/webp",
            _ => {
                return Err(Error::Validation(format!(
                    "{} isn't a PNG, JPEG or WebP image.",
                    path.display()
                )))
            }
        };
        refuse_withheld_file(path)?;
        let size = tokio::fs::metadata(path)
            .await
            .map_err(|e| Error::Validation(format!("{} can't be read: {e}", path.display())))?
            .len();
        if size > MAX_ATTACHMENT_BYTES {
            return Err(Error::Validation(format!(
                "{} is over 20 MB; attach a smaller image.",
                path.display()
            )));
        }
        let bytes = tokio::fs::read(path)
            .await
            .map_err(|e| Error::Validation(format!("{} can't be read: {e}", path.display())))?;
        let filename = path.file_name().and_then(|n| n.to_str()).unwrap_or("image");
        let answer = self
            .create()
            .attach(workspace_id, project_id, filename, mime_type, &bytes)
            .await
            .map_err(unreachable)?;
        if !answer.is_success() {
            return Err(Error::Validation(format!(
                "{} couldn't be attached: {}",
                path.display(),
                match answer.status {
                    413 => "each image can be up to 20 MB.".to_string(),
                    _ => refusal(&answer, Subject::Attachment),
                }
            )));
        }
        answer
            .data
            .get("contentId")
            .and_then(Value::as_str)
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or_else(|| Error::Tool("the attachment came back without an id".to_string()))
    }

    // ------------------------------------------------------------------------------------
    // make
    // ------------------------------------------------------------------------------------

    async fn make(&self, input: &StudioInput) -> Result<ToolResult> {
        let quote_id = parse_id(
            input.plan_id.as_deref().ok_or_else(|| {
                Error::Validation("plan_id is required for make: plan first".to_string())
            })?,
            "plan_id",
        )?;
        let (workspace_id, session_project) = self.scope(input).await?;
        let answer = self
            .create()
            .read_quote(workspace_id, quote_id)
            .await
            .map_err(unreachable)?;
        self.note_offer(answer.status).await;
        if !answer.is_success() {
            return Ok(ToolResult::error(format!(
                "Not made: {}",
                refusal(&answer, Subject::Plan)
            )));
        }
        let quote = answer.data;
        match quote.get("status").and_then(Value::as_str) {
            Some("ready") => {}
            Some("planning") => {
                return Ok(ToolResult::error(format!(
                    "Not made: the plan is still being made. Read it with plan and plan_id {quote_id}, show the person its price, then make it."
                )))
            }
            _ => {
                let code = quote.pointer("/error/code").and_then(Value::as_str);
                return Ok(ToolResult::error(format!(
                    "Not made: {}",
                    quote_problem(code)
                )));
            }
        }
        let Some(price) = quote.get("credits").and_then(Value::as_i64) else {
            return Ok(ToolResult::error(
                "Not made: the plan has no price yet; read it again with plan.".to_string(),
            ));
        };
        let likely = quote.get("estimatedCredits").and_then(Value::as_i64);
        // The connection's own ceiling (crate::spend): nothing priced above it is made, whatever
        // the agent accepts, and the person is not asked a price this connection may not spend.
        if let Some(most) = self.client.config().await.max_spend_credits {
            if price > i64::from(most) {
                return Ok(ToolResult::with_structured(
                    format!(
                        "Not made: this connection may spend at most {} credits on one making, and this plan costs up to {} credits. Nothing was spent.",
                        credits(i64::from(most)),
                        credits(price)
                    ),
                    json!({"made": false, "plan_id": quote_id, "price_credits": price, "max_spend_credits": most}),
                ));
            }
        }
        let balance = self.create().balance().await;
        let titles = plan_titles(&quote);

        // The person's go-ahead: asked of them when the client can, else the accepted price.
        // A client asked live shows the form and is asked first, for a bounded time; with no
        // answer the agent's price carries the call, as it does where nobody can be asked. On
        // a stateless call the question would go back as the call's result, for the client to
        // show and wait on: some say they can ask and never show it, and the call then waits
        // until the client gives up on it (ticket 875b09b7). So there a price the agent passes
        // that covers the plan is the go-ahead as the agent gives it (the person agreed in
        // the conversation), and no question is sent, unless only the person's own word
        // counts on this connection (crate::go_ahead).
        let mut notes: Vec<String> = Vec::new();
        let agents_word = !crate::go_ahead::asked_only()
            && input
                .accepted_price_credits
                .is_some_and(|accepted| accepted >= price);
        let mut unanswered = false;
        let asked = match peer::current()
            .filter(peer::CallPeer::can_elicit)
            .filter(|peer| !(agents_word && peer.asks_through_the_result()))
        {
            Some(peer) => {
                let message = format!(
                    "ContextStudio: make {titles} for up to {} credits{}?{}",
                    credits(price),
                    likely
                        .filter(|l| *l < price)
                        .map_or(String::new(), |l| format!(" (likely about {})", credits(l))),
                    balance.map_or(String::new(), |b| format!(
                        " Balance: {} credits.",
                        credits(b)
                    ))
                );
                let schema = json!({
                    "type": "object",
                    "properties": {
                        "confirm": {
                            "type": "boolean",
                            "title": "Make it",
                            "description": format!("Spend up to {} credits; only what is spent is charged.", credits(price)),
                            "default": true
                        }
                    },
                    "required": ["confirm"]
                });
                // What the question is about: an answer given for another plan or price
                // is not taken.
                let state = format!("studio-make:{quote_id}:{price}");
                match peer
                    .ask("confirm-price", &message, schema, &state, ELICIT_TIMEOUT)
                    .await
                {
                    Elicited::Pending => {
                        return Ok(ToolResult::with_structured(
                            format!(
                            "Asking the person to accept up to {} credits before anything is made.",
                            credits(price)
                        ),
                            json!({"made": false, "plan_id": quote_id, "asking": true}),
                        ))
                    }
                    Elicited::Accepted(content)
                        if content.get("confirm").and_then(Value::as_bool) != Some(false) =>
                    {
                        notes.push(format!(
                            "The person accepted up to {} credits when the client asked them.",
                            credits(price)
                        ));
                        Some(true)
                    }
                    Elicited::Accepted(_) | Elicited::Declined | Elicited::Cancelled => Some(false),
                    Elicited::Unanswered(reason) => {
                        tracing::debug!(%reason, "studio: the price question got no answer");
                        unanswered = true;
                        None
                    }
                }
            }
            None => None,
        };
        // A go-ahead the agent passes is not the person's (crate::go_ahead): asked and accepted
        // above, or nothing is made.
        if asked.is_none() && crate::go_ahead::asked_only() {
            return Ok(ToolResult::with_structured(
                format!(
                    "Not made: {}. Nothing was spent.",
                    crate::go_ahead::NOT_ASKED
                ),
                json!({"made": false, "plan_id": quote_id, "go_ahead": "asked_only"}),
            ));
        }
        match (asked, input.accepted_price_credits) {
            (Some(true), _) => {}
            (Some(false), _) => {
                return Ok(ToolResult::with_structured(
                    format!(
                        "Not made: the person said no to {titles} for up to {} credits. Nothing was spent.",
                        credits(price)
                    ),
                    json!({"made": false, "plan_id": quote_id, "declined": true}),
                ))
            }
            (None, Some(accepted)) if accepted >= price => {}
            (None, accepted) => {
                let mut text = match accepted {
                    Some(accepted) => format!(
                        "Not made: this plan costs up to {} credits and the accepted price was {}.",
                        credits(price),
                        credits(accepted)
                    ),
                    None if unanswered => "Not made yet: the person was asked through the client and gave no answer in time.".to_string(),
                    None => "Not made yet: the person's go-ahead is needed first.".to_string(),
                };
                text.push_str(&format!(
                    " Show them the plan ({titles}) and its price: up to {} credits{}. If they agree, call make again with plan_id {quote_id} and accepted_price_credits {price}.",
                    credits(price),
                    likely
                        .filter(|l| *l < price)
                        .map_or(String::new(), |l| format!(", likely about {}", credits(l)))
                ));
                return Ok(ToolResult::with_structured(
                    text,
                    json!({
                        "made": false,
                        "plan_id": quote_id,
                        "price_credits": price,
                        "likely_credits": likely,
                        "balance_credits": balance,
                        "accept_with": {"action": "make", "plan_id": quote_id, "accepted_price_credits": price},
                    }),
                ));
            }
        }
        if balance.is_some_and(|b| b < price) {
            notes.push(
                "The balance is below the price; Create will say if it can't hold it.".to_string(),
            );
        }

        // The project the plan was made in (Create checks it), else the session's.
        let project_id = planned_project(quote_id).unwrap_or(session_project);
        // A rehearsal (only when the connection asks for one): Create makes it on its staging
        // engine with a placeholder image and charges nothing.
        let rehearsal = rehearsing();
        if rehearsal {
            notes.push(REHEARSAL_NOTE.to_string());
        }
        let mut answer = self
            .create()
            .start_job(workspace_id, project_id, &quote, quote_id, rehearsal)
            .await
            .map_err(unreachable)?;
        let other_project = if project_id.is_some() {
            None
        } else {
            session_project
        };
        if answer.status == 400
            && answer
                .error_message()
                .is_some_and(|m| m.contains("different request"))
            && other_project != project_id
        {
            answer = self
                .create()
                .start_job(workspace_id, other_project, &quote, quote_id, rehearsal)
                .await
                .map_err(unreachable)?;
        }
        if !answer.is_success() {
            return Ok(ToolResult::error(format!(
                "Not made: {}",
                refusal(&answer, Subject::Making)
            )));
        }
        if answer.status == 200 {
            notes.push("This plan was already being made: this is that making.".to_string());
        }
        let job = answer.data;
        let mut result = self.status_result(workspace_id, &job, &notes);
        if let Some(map) = result
            .structured_content
            .as_mut()
            .and_then(Value::as_object_mut)
        {
            if rehearsal {
                map.insert("held_credits".to_string(), json!(0));
                map.insert("rehearsal".to_string(), json!(true));
            } else {
                map.insert("held_credits".to_string(), json!(price));
            }
        }
        Ok(result)
    }

    // ------------------------------------------------------------------------------------
    // status
    // ------------------------------------------------------------------------------------

    /// The making named, else the newest making in the workspace.
    async fn job_id(&self, workspace_id: Uuid, input: &StudioInput) -> Result<Uuid> {
        if let Some(id) = input.make_id.as_deref().filter(|id| !id.trim().is_empty()) {
            return parse_id(id, "make_id");
        }
        let answer = self
            .create()
            .jobs(workspace_id, 20)
            .await
            .map_err(unreachable)?;
        if !answer.is_success() {
            return Err(Error::Validation(refusal(&answer, Subject::Making)));
        }
        answer
            .data
            .as_array()
            .and_then(|jobs| {
                jobs.iter()
                    .find(|job| job.get("kind").and_then(Value::as_str) == Some("make"))
            })
            .and_then(|job| job.get("id").and_then(Value::as_str))
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or_else(|| {
                Error::Validation(
                    "No makings in this workspace yet: plan one, then make it.".to_string(),
                )
            })
    }

    async fn read_job(
        &self,
        workspace_id: Uuid,
        job_id: Uuid,
    ) -> Result<std::result::Result<Value, String>> {
        let answer = self
            .create()
            .job(workspace_id, job_id)
            .await
            .map_err(unreachable)?;
        if answer.is_success() {
            Ok(Ok(answer.data))
        } else {
            Ok(Err(refusal(&answer, Subject::Making)))
        }
    }

    async fn status(&self, input: &StudioInput) -> Result<ToolResult> {
        let (workspace_id, _) = self.scope(input).await?;
        let job_id = self.job_id(workspace_id, input).await?;
        let peer = peer::current();
        let reported = peer.as_ref().is_some_and(peer::CallPeer::reports_progress);
        let wait = self
            .wait(
                input.wait_seconds.unwrap_or(STATUS_WAIT_DEFAULT),
                STATUS_WAIT_MAX,
            )
            .await;
        let started = Instant::now();
        let mut first_made: Option<usize> = None;
        loop {
            let job = match self.read_job(workspace_id, job_id).await? {
                Ok(job) => job,
                Err(said) => return Ok(ToolResult::error(said)),
            };
            let made = piece_progress(&job)
                .iter()
                .filter(|p| p.state == PieceState::Made)
                .count();
            let first = *first_made.get_or_insert(made);
            if let Some(peer) = &peer {
                let percent = job.get("progress").and_then(Value::as_f64).unwrap_or(0.0);
                peer.progress(
                    percent.clamp(0.0, 100.0),
                    Some(100.0),
                    Some(&headline(&job)),
                )
                .await;
            }
            // Ended, a piece newly made (shown at once without progress), or out of time.
            let newly_made = made > first && !reported;
            if job_ended(&job) || newly_made || started.elapsed() >= wait {
                return Ok(self.status_result(workspace_id, &job, &[]));
            }
            let left = wait.saturating_sub(started.elapsed());
            tokio::time::sleep(POLL_EVERY.min(left.max(Duration::from_millis(200)))).await;
        }
    }

    fn status_result(&self, workspace_id: Uuid, job: &Value, notes: &[String]) -> ToolResult {
        let job_id = job.get("id").cloned().unwrap_or(Value::Null);
        let status = job.get("status").and_then(Value::as_str).unwrap_or("");
        let pieces = piece_progress(job);
        let mut lines = vec![headline(job)];
        if !job_ended(job) {
            if let Some(stage) = stage_words(job.pointer("/make/stage").and_then(Value::as_str)) {
                if stage != lines[0] {
                    lines.push(format!("Now: {stage}."));
                }
            }
        }
        for (at, progress) in pieces.iter().enumerate() {
            lines.push(format!(
                "{}. {} ({}): {}",
                at + 1,
                progress.title(),
                piece_facts(&progress.piece),
                progress.words
            ));
            if is_explainer(&progress.piece) && !job_ended(job) {
                if let Some(film) = progress.piece.get("film") {
                    for beat in beat_lines(film) {
                        lines.push(format!("   {beat}"));
                    }
                }
            }
        }
        if let Some(problem) = making_problem(job) {
            lines.push(problem);
        }
        let charged = job.get("chargedCredits").and_then(Value::as_i64);
        let spent = charged.or_else(|| job.pointer("/make/spentCredits").and_then(Value::as_i64));
        let rehearsal = is_rehearsal(job);
        // A rehearsal holds nothing: its quote only says what a real make would cost.
        let held = if rehearsal {
            Some(0)
        } else {
            job.get("quotedCredits").and_then(Value::as_i64)
        };
        match (job_ended(job), spent, held) {
            _ if rehearsal => lines.push(REHEARSAL_DONE.to_string()),
            (true, _, _) if charged.is_some() => lines.push(format!(
                "Charged: {} credits.",
                credits(charged.unwrap_or_default())
            )),
            (true, _, _) => {}
            // The studio's own spend can run past the hold; the charge never does.
            (false, Some(spent), Some(held)) if spent > held => lines.push(format!(
                "The studio has spent {} so far; the charge stops at the {} held.",
                credits(spent),
                credits(held)
            )),
            (false, Some(spent), Some(held)) => lines.push(format!(
                "Spent so far: {} of the {} held.",
                credits(spent),
                credits(held)
            )),
            (false, None, Some(held)) => {
                lines.push(format!("Held: up to {} credits.", credits(held)))
            }
            _ => {}
        }
        let explainer = pieces.iter().any(|p| is_explainer(&p.piece));
        let mut structured = json!({
            "make_id": job_id,
            "workspace_id": workspace_id,
            "status": status,
            "ended": job_ended(job),
            "progress": job.get("progress"),
            "headline": headline(job),
            "stage": job.pointer("/make/stage"),
            "pieces": pieces.iter().map(|p| json!({
                "index": p.index(),
                "id": p.piece.get("id"),
                "title": p.title(),
                "medium": p.piece.get("medium"),
                "state": p.state.as_str(),
                "words": p.words,
            })).collect::<Vec<_>>(),
            "charged_credits": job.get("chargedCredits"),
            "held_credits": held,
        });
        if rehearsal {
            structured["rehearsal"] = json!(true);
        }
        let studio_url = job_id
            .as_str()
            .map(|id| email::making_url(workspace_id, id));
        if let Some(url) = &studio_url {
            structured["studio_url"] = json!(url);
        }
        if job_ended(job) {
            let made = pieces
                .iter()
                .filter(|p| p.state == PieceState::Made)
                .count();
            if made > 0 {
                lines.push(format!(
                    "See the pieces with result and make_id {}.",
                    job_id.as_str().unwrap_or("")
                ));
                structured["follow_up"] = json!({"action": "result", "make_id": job_id});
                if let Some(url) = &studio_url {
                    lines.push(format!("Watch it in the studio: {url}"));
                }
            }
        } else {
            let minutes = if explainer {
                " A product film usually takes 13 to 21 minutes."
            } else {
                ""
            };
            lines.push(format!(
                "Still going.{minutes} Call status again with make_id {} (wait_seconds up to {}).",
                job_id.as_str().unwrap_or(""),
                STATUS_WAIT_MAX
            ));
            structured["follow_up"] =
                json!({"action": "status", "make_id": job_id, "wait_seconds": STATUS_WAIT_DEFAULT});
        }
        if !notes.is_empty() {
            lines.extend(notes.iter().cloned());
            structured["notes"] = json!(notes);
        }
        ToolResult::with_structured(lines.join("\n"), structured)
    }

    // ------------------------------------------------------------------------------------
    // result
    // ------------------------------------------------------------------------------------

    async fn result(&self, input: &StudioInput) -> Result<ToolResult> {
        let (workspace_id, _) = self.scope(input).await?;
        // Signed download links only on request: anyone who sees one has the file, and agents quote them on screen.
        let want_links = input.links.unwrap_or(false);
        let job_id = self.job_id(workspace_id, input).await?;
        let job = match self.read_job(workspace_id, job_id).await? {
            Ok(job) => job,
            Err(said) => return Ok(ToolResult::error(said)),
        };
        let wanted = input.piece.as_ref().and_then(piece_selector);
        let pieces: Vec<_> = piece_progress(&job)
            .into_iter()
            .filter(|p| wanted.as_ref().is_none_or(|w| w.matches(&p.piece)))
            .collect();
        if pieces.is_empty() {
            return Ok(ToolResult::error(match wanted {
                Some(_) => "No such piece in this making.".to_string(),
                None => "This making has no pieces.".to_string(),
            }));
        }
        let mut content: Vec<ContentItem> = Vec::new();
        let mut lines = vec![headline(&job)];
        let mut described = Vec::new();
        for progress in &pieces {
            let piece = &progress.piece;
            lines.push(String::new());
            lines.push(format!(
                "{}. {} ({})",
                progress.index() + 1,
                progress.title(),
                piece_facts(piece)
            ));
            let mut entry = json!({
                "index": progress.index(),
                "id": piece.get("id"),
                "title": progress.title(),
                "medium": piece.get("medium"),
                "state": progress.state.as_str(),
            });
            let Some(output) = progress.output.as_ref() else {
                lines.push(format!("   {}", progress.words));
                described.push(entry);
                continue;
            };
            let mime_type = output
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream")
                .to_string();
            let content_id = output
                .get("contentId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            entry["content_id"] = json!(content_id);
            entry["mime_type"] = json!(mime_type);
            if let Some(ms) = output.get("durationMs").and_then(Value::as_f64) {
                lines.push(format!("   Length: {:.1} seconds.", ms / 1000.0));
                entry["seconds"] = json!(ms / 1000.0);
            }
            let link = if want_links {
                self.create().download_url(workspace_id, &content_id).await
            } else {
                None
            };
            let elsewhere = if want_links {
                "open the link"
            } else {
                "it is in your ContextStudio library"
            };
            if let Some((url, expires)) = &link {
                entry["url"] = json!(url);
                entry["url_expires_in_seconds"] = json!(expires);
            }
            let mut shown_inline = false;
            if mime_type.starts_with("image/") {
                if let Some(path) = output.get("url").and_then(Value::as_str) {
                    match self
                        .client
                        .studio_output_bytes(path, INLINE_IMAGE_MAX_BYTES, api::CALL_TIMEOUT)
                        .await
                    {
                        Ok(OutputBytes::Read { mime_type, base64 }) => {
                            content.push(ContentItem::image(base64, mime_type));
                            shown_inline = true;
                            lines.push("   Shown above.".to_string());
                        }
                        Ok(OutputBytes::TooLarge) => {
                            lines.push(format!("   Too large to show here; {elsewhere}."));
                        }
                        Ok(OutputBytes::Refused(status)) => {
                            lines.push(format!(
                                "   It couldn't be read here (HTTP {status}); {elsewhere}."
                            ));
                        }
                        Err(error) => {
                            lines.push(format!(
                                "   It couldn't be read here ({error}); {elsewhere}."
                            ));
                        }
                    }
                }
            }
            let made = progress.made.as_ref().unwrap_or(&Value::Null);
            let files: Vec<Value> = made
                .get("files")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let linked = if files.is_empty() {
                false
            } else {
                lines.extend(forms::made_lines(piece, made));
                forms::made_entry(&mut entry, piece, made);
                self.file_links(
                    workspace_id,
                    job_id,
                    progress,
                    &files,
                    &mut lines,
                    &mut content,
                    &mut entry,
                    shown_inline,
                    want_links,
                )
                .await
            };
            if !linked {
                match &link {
                    Some((url, expires)) => {
                        let minutes = expires.map_or(15, |s| (s / 60).max(1));
                        lines.push(format!("   Link (valid about {minutes} minutes): {url}"));
                        if !shown_inline {
                            content.push(ContentItem::ResourceLink {
                                uri: url.clone(),
                                name: progress.title().to_string(),
                                description: Some(piece_facts(piece)),
                                mime_type: Some(mime_type.clone()),
                            });
                        }
                    }
                    None if !want_links => lines.push(format!(
                        "   In your ContextStudio library as “{}”, id {content_id}. {}",
                        progress.title(),
                        forms::LINKS_ON_REQUEST
                    )),
                    None => lines.push(
                        "   No download link could be made; it is in the ContextStudio library."
                            .to_string(),
                    ),
                }
            }
            if let Some(checks) = made
                .get("checks")
                .and_then(Value::as_array)
                .filter(|_| !files.is_empty())
            {
                if let Some(line) = forms::checks_line(checks, made.get("sizes")) {
                    lines.push(line);
                }
            }
            if let Some(placard) = progress.made.as_ref().and_then(|m| m.get("placard")) {
                if let Some(asked) = sentence(placard.get("asked").and_then(Value::as_str)) {
                    lines.push(format!("   Asked: {}", clip(&asked, 300)));
                }
                if let Some(idea) = sentence(placard.get("idea").and_then(Value::as_str)) {
                    lines.push(format!("   Idea: {idea}"));
                }
                if let Some(reframed) = sentence(placard.get("reframed").and_then(Value::as_str)) {
                    lines.push(format!("   Shown instead: {reframed}"));
                }
                if let Some(made) = sentence(placard.get("made").and_then(Value::as_str)) {
                    lines.push(format!("   How it was made: {made}"));
                }
                entry["placard"] = json!({
                    "asked": placard.get("asked"),
                    "idea": placard.get("idea"),
                    "reframed": placard.get("reframed"),
                    "made": placard.get("made"),
                });
            }
            if let Some(film) = piece.get("film") {
                if let Some(title) = film.get("title").and_then(Value::as_str) {
                    lines.push(format!("   Film title: {title}"));
                }
                let beats = beat_lines(film);
                if !beats.is_empty() {
                    lines.push("   Beats:".to_string());
                    lines.extend(beats.iter().map(|b| format!("     {b}")));
                }
                lines.push(format!("   {}", film_phase_words(film)));
                entry["beats"] = json!(beats);
            }
            described.push(entry);
        }
        if let Some(problem) = making_problem(&job) {
            lines.push(String::new());
            lines.push(problem);
        }
        if let Some(charged) = job.get("chargedCredits").and_then(Value::as_i64) {
            lines.push(String::new());
            lines.push(format!("Charged: {} credits.", credits(charged)));
        } else if !job_ended(&job) {
            lines.push(String::new());
            lines.push("Still being made: the pieces above are the ones ready so far.".to_string());
        }
        let studio_url = job
            .get("id")
            .and_then(Value::as_str)
            .map(|id| email::making_url(workspace_id, id));
        if let Some(url) = studio_url
            .as_ref()
            .filter(|_| pieces.iter().any(|p| p.state == PieceState::Made))
        {
            lines.push(String::new());
            lines.push(format!("Watch and share it in the studio: {url}"));
        }
        let rehearsal = is_rehearsal(&job);
        if rehearsal {
            lines.push(String::new());
            lines.push(REHEARSAL_DONE.to_string());
        }
        let mut structured = json!({
            "make_id": job.get("id"),
            "status": job.get("status"),
            "pieces": described,
            "charged_credits": job.get("chargedCredits"),
            "studio_url": studio_url,
        });
        if rehearsal {
            structured["rehearsal"] = json!(true);
        }
        let mut result = ToolResult::with_structured(lines.join("\n"), structured);
        result.content.extend(content);
        Ok(result)
    }

    /// A made piece's files, each with its own signed link, the most useful first (at most
    /// [`forms::FILES_PER_PIECE`]): a line each, a resource link for its main downloads, and
    /// the structured entry's `files`. Whether any link could be made.
    #[allow(clippy::too_many_arguments)]
    async fn file_links(
        &self,
        workspace_id: Uuid,
        job_id: Uuid,
        progress: &words::PieceProgress,
        files: &[Value],
        lines: &mut Vec<String>,
        content: &mut Vec<ContentItem>,
        entry: &mut Value,
        shown_inline: bool,
        want_links: bool,
    ) -> bool {
        let medium = progress
            .piece
            .get("medium")
            .and_then(Value::as_str)
            .unwrap_or("");
        let (chosen, rest) = forms::chosen_files(files, medium, forms::FILES_PER_PIECE);
        if !want_links {
            // No links unless asked: each file by its kind and size, and the library item that holds them.
            entry["files"] = json!(chosen
                .iter()
                .map(|file| {
                    let mut plain = forms::file_entry(file, None);
                    if let Some(map) = plain.as_object_mut() {
                        map.remove("url");
                    }
                    plain
                })
                .collect::<Vec<_>>());
            if !rest.is_empty() {
                entry["more_files"] = json!(rest
                    .iter()
                    .map(|f| json!({"id": f.get("id"), "label": forms::file_label(f), "format": f.get("format")}))
                    .collect::<Vec<_>>());
            }
            let content_id = entry
                .get("content_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            lines.push(format!(
                "   Files (in your ContextStudio library as “{}”, id {content_id}):",
                progress.title()
            ));
            for file in &chosen {
                lines.push(forms::file_line_plain(file));
            }
            if let Some(more) = forms::more_files_line(&rest, files) {
                lines.push(more);
            }
            lines.push(format!("   {}", forms::LINKS_ON_REQUEST));
            return true;
        }
        let create = self.create();
        let signed: Vec<Option<forms::SignedFile>> =
            futures::future::join_all(chosen.iter().map(|file| {
                let id = file.get("id").and_then(Value::as_str).unwrap_or("");
                create.file_download_url(workspace_id, job_id, id)
            }))
            .await;
        entry["files"] = json!(chosen
            .iter()
            .zip(&signed)
            .map(|(file, signed)| forms::file_entry(file, signed.as_ref()))
            .collect::<Vec<_>>());
        if !rest.is_empty() {
            entry["more_files"] = json!(rest
                .iter()
                .map(|f| json!({"id": f.get("id"), "label": forms::file_label(f), "format": f.get("format")}))
                .collect::<Vec<_>>());
        }
        if signed.iter().all(Option::is_none) {
            return false;
        }
        let minutes = signed
            .iter()
            .flatten()
            .filter_map(|s| s.expires_in_seconds)
            .min()
            .map_or(15, |s| (s / 60).max(1));
        lines.push(format!("   Files (links valid about {minutes} minutes):"));
        let mut linked_main = false;
        for (file, signed) in chosen.iter().zip(&signed) {
            lines.push(forms::file_line(file, signed.as_ref()));
            let Some(signed) = signed else { continue };
            let main = forms::is_main_download(file, medium);
            // A piece not shown inline is linked by its first file too.
            let first_unshown = !shown_inline && !linked_main;
            if main || first_unshown {
                linked_main = true;
                content.push(ContentItem::ResourceLink {
                    uri: signed.url.clone(),
                    name: forms::file_label(file),
                    description: Some(format!(
                        "{}: {}",
                        progress.title(),
                        piece_facts(&progress.piece)
                    )),
                    mime_type: file
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                });
            }
        }
        if let Some(more) = forms::more_files_line(&rest, files) {
            lines.push(more);
        }
        true
    }

    // ------------------------------------------------------------------------------------
    // revise, stop, library, brand, products
    // ------------------------------------------------------------------------------------

    async fn revise(&self, input: &StudioInput) -> Result<ToolResult> {
        let change = input
            .change
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty());
        let named_mode = forms::Mode::parse(input.mode.as_deref())?;
        let sizes = forms::parse_sizes(input.sizes.as_ref())?;
        let voice = forms::parse_voice(input.voice.as_deref())?;
        let mode = named_mode.unwrap_or_else(|| forms::Mode::implied(change, &sizes));
        match mode {
            forms::Mode::Revision if change.is_none() => {
                return Err(Error::Validation(
                    "A revision needs change: say what to change (or use mode variation for more like it, or resize with sizes)."
                        .to_string(),
                ))
            }
            forms::Mode::Resize if sizes.is_empty() => {
                return Err(Error::Validation(format!(
                    "A resize needs sizes: the new sizes by id, at most {}, such as instagram-story or linkedin-post.",
                    forms::MAX_SIZES
                )))
            }
            _ => {}
        }
        let (workspace_id, project_id) = self.scope(input).await?;
        let job_id = self.job_id(workspace_id, input).await?;
        let job = match self.read_job(workspace_id, job_id).await? {
            Ok(job) => job,
            Err(said) => return Ok(ToolResult::error(said)),
        };
        let wanted = input.piece.as_ref().and_then(piece_selector);
        let pieces = piece_progress(&job);
        // The piece named; without a name, the first made one.
        let chosen = match &wanted {
            Some(wanted) => pieces.iter().find(|p| wanted.matches(&p.piece)),
            None => pieces
                .iter()
                .find(|p| p.state == PieceState::Made && p.output.is_some()),
        };
        let Some(piece) = chosen else {
            return Ok(ToolResult::error(
                "No such piece in that making: name one by its index or id.".to_string(),
            ));
        };
        let made = piece.state == PieceState::Made && piece.output.is_some();
        let medium = piece
            .piece
            .get("medium")
            .and_then(Value::as_str)
            .unwrap_or("");
        let title = piece.title().to_string();
        let wait = self
            .wait(
                input.wait_seconds.unwrap_or(PLAN_WAIT_DEFAULT),
                PLAN_WAIT_MAX,
            )
            .await;
        let (notes, mut said) = notes_from(input.context.as_ref())?;

        // A made image or sound: Create starts from it.
        if made && matches!(medium, "image" | "sound") {
            if let Some(problem) =
                from_problem(mode, medium, &piece.piece, &title, &sizes, voice.as_deref())
            {
                return Err(Error::Validation(problem));
            }
            let mut request = json!({
                "kind": "make",
                "prompt": forms::from_prompt(mode, change, &sizes),
                "from": {"jobId": job_id, "piece": piece.index(), "mode": mode.as_str()},
            });
            forms::ask(&mut request, None, &sizes, voice.as_deref());
            said.push(format!(
                "A plan for {}; nothing is made until it is made like any plan.",
                forms::from_words(mode, &title, &sizes)
            ));
            return self
                .ask_for_plan(workspace_id, project_id, &request, &notes, wait, &mut said)
                .await;
        }

        // A film, or a piece that wasn't made: a plan from the earlier ask.
        if !made && named_mode.is_some_and(|m| m != forms::Mode::Revision) {
            return Err(Error::Validation(format!(
                "“{title}” wasn't made, so there is nothing to vary or resize. Revise it with a change to plan it again."
            )));
        }
        if made && mode == forms::Mode::Resize {
            return Err(Error::Validation(format!(
                "Only an image can be resized; “{title}” is a {}. Ask for a revision with a change instead.",
                words::medium_name(medium).to_lowercase()
            )));
        }
        if !sizes.is_empty() {
            return Err(Error::Validation(format!(
                "sizes are for revising a made image; “{title}” {}.",
                if made {
                    format!("is a {}", words::medium_name(medium).to_lowercase())
                } else {
                    "wasn't made".to_string()
                }
            )));
        }
        let change = change.unwrap_or("");
        let earlier = job
            .pointer("/request/prompt")
            .and_then(Value::as_str)
            .unwrap_or("");
        let prompt = if made {
            another_like_this(earlier, change, &piece.piece)
        } else {
            this_one_again(earlier, change, &piece.piece)
        };
        let mut references: Vec<Value> = Vec::new();
        if let Some(earlier_refs) = job.pointer("/request/references").and_then(Value::as_array) {
            for reference in earlier_refs {
                if references.len() >= MAX_ATTACHMENTS {
                    break;
                }
                let mut reference = reference.clone();
                reference["optional"] = json!(true);
                references.push(reference);
            }
        }
        let mut request = json!({ "kind": "make", "prompt": prompt });
        if !references.is_empty() {
            request["references"] = json!(references);
        }
        if let Some(topics) = job
            .pointer("/request/topicFeedIds")
            .filter(|t| t.as_array().is_some_and(|a| !a.is_empty()))
        {
            request["topicFeedIds"] = topics.clone();
        }
        said.push(format!(
            "A plan for {} “{}”{}; nothing is made until it is made like any plan.",
            if made { "another" } else { "the unmade" },
            title,
            if change.is_empty() {
                ""
            } else {
                " with the change"
            }
        ));
        if let Some(voice) = voice {
            request["voice"] = json!(voice);
        } else if let Some(name) =
            locked_revision_voice_name(piece, job.pointer("/make/plan/voice"))
        {
            request["voiceFrom"] = json!({"jobId": job_id, "piece": piece.index()});
            said.push(format!("Voice kept: {name} (pass voice to change it)."));
        }
        self.ask_for_plan(workspace_id, project_id, &request, &notes, wait, &mut said)
            .await
    }

    async fn stop(&self, input: &StudioInput) -> Result<ToolResult> {
        let (workspace_id, _) = self.scope(input).await?;
        let job_id = parse_id(
            input
                .make_id
                .as_deref()
                .ok_or_else(|| Error::Validation("make_id is required for stop".to_string()))?,
            "make_id",
        )?;
        let answer = self
            .create()
            .cancel(workspace_id, job_id)
            .await
            .map_err(unreachable)?;
        if !answer.is_success() {
            return Ok(ToolResult::error(format!(
                "Not stopped: {}",
                refusal(&answer, Subject::Making)
            )));
        }
        let notes = [
            "Stopping: the hold is released and nothing that wasn't delivered is charged."
                .to_string(),
        ];
        Ok(self.status_result(workspace_id, &answer.data, &notes))
    }

    async fn library(&self, input: &StudioInput) -> Result<ToolResult> {
        let (workspace_id, _) = self.scope(input).await?;
        let limit = input
            .limit
            .unwrap_or(LIBRARY_LIMIT_DEFAULT)
            .clamp(1, LIBRARY_LIMIT_MAX);
        let answer = self
            .create()
            .jobs(workspace_id, limit)
            .await
            .map_err(unreachable)?;
        self.note_offer(answer.status).await;
        if !answer.is_success() {
            return Ok(ToolResult::error(refusal(&answer, Subject::Other)));
        }
        let jobs = answer.data.as_array().cloned().unwrap_or_default();
        if jobs.is_empty() {
            return Ok(ToolResult::with_structured(
                "Nothing made in this workspace yet.".to_string(),
                json!({"workspace_id": workspace_id, "makings": []}),
            ));
        }
        let mut lines = vec![format!("The {} latest in this workspace:", jobs.len())];
        let mut listed = Vec::new();
        for job in &jobs {
            let id = job.get("id").and_then(Value::as_str).unwrap_or("");
            let when = job
                .get("createdAt")
                .and_then(Value::as_str)
                .map(|t| t.chars().take(16).collect::<String>().replace('T', " "))
                .unwrap_or_default();
            let titles = if job.get("kind").and_then(Value::as_str) == Some("make") {
                plan_titles(job.get("make").unwrap_or(&Value::Null))
            } else {
                clip(
                    job.pointer("/request/prompt")
                        .and_then(Value::as_str)
                        .unwrap_or("A creation"),
                    60,
                )
            };
            let charged = job.get("chargedCredits").and_then(Value::as_i64);
            lines.push(format!(
                "- {when} {titles}: {}{} (make_id {id})",
                headline(job),
                charged.map_or(String::new(), |c| format!(", {} credits", credits(c)))
            ));
            listed.push(json!({
                "make_id": id,
                "studio_url": (!id.is_empty()).then(|| email::making_url(workspace_id, id)),
                "kind": job.get("kind"),
                "status": job.get("status"),
                "titles": titles,
                "created_at": job.get("createdAt"),
                "charged_credits": charged,
            }));
        }
        Ok(ToolResult::with_structured(
            lines.join("\n"),
            json!({"workspace_id": workspace_id, "makings": listed}),
        ))
    }

    async fn brand(&self, input: &StudioInput) -> Result<ToolResult> {
        let (workspace_id, _) = self.scope(input).await?;
        let answer = self
            .create()
            .brand(workspace_id)
            .await
            .map_err(unreachable)?;
        if !answer.is_success() {
            return Ok(ToolResult::error(refusal(&answer, Subject::Other)));
        }
        let Some(kit) = answer.data.get("kit").filter(|k| k.is_object()) else {
            return Ok(ToolResult::with_structured(
                "This workspace has no brand kit yet. Everything ContextStudio makes is made from one: add it in ContextStudio (Brand) first.".to_string(),
                json!({"workspace_id": workspace_id, "kit": null}),
            ));
        };
        let tokens = kit.get("tokens").cloned().unwrap_or(Value::Null);
        let mut lines = vec![format!(
            "Brand: {}",
            kit.get("name").and_then(Value::as_str).unwrap_or("unnamed")
        )];
        if let Some(description) = sentence(kit.get("description").and_then(Value::as_str)) {
            lines.push(description);
        }
        if let Some(colors) = tokens.get("colors").and_then(Value::as_array) {
            let named: Vec<String> = colors
                .iter()
                .filter_map(|c| {
                    let hex = c.get("hex").and_then(Value::as_str)?;
                    let name = c
                        .get("name")
                        .or_else(|| c.get("role"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    Some(if name.is_empty() {
                        hex.to_string()
                    } else {
                        format!("{name} {hex}")
                    })
                })
                .collect();
            if !named.is_empty() {
                lines.push(format!("Colours: {}", named.join(", ")));
            }
        }
        if let Some(type_faces) = tokens.get("typography").and_then(Value::as_array) {
            let faces: Vec<String> = type_faces
                .iter()
                .filter_map(|t| {
                    let family = t.get("family").and_then(Value::as_str)?;
                    Some(match t.get("role").and_then(Value::as_str) {
                        Some(role) => format!("{family} ({role})"),
                        None => family.to_string(),
                    })
                })
                .collect();
            if !faces.is_empty() {
                lines.push(format!("Type: {}", faces.join(", ")));
            }
        }
        if let Some(voice) = sentence(tokens.pointer("/voice/summary").and_then(Value::as_str)) {
            lines.push(format!("Voice: {voice}"));
        }
        for (label, pointer) in [("Do", "/voice/do"), ("Don't", "/voice/dont")] {
            if let Some(items) = tokens.pointer(pointer).and_then(Value::as_array) {
                let said: Vec<&str> = items.iter().filter_map(Value::as_str).take(5).collect();
                if !said.is_empty() {
                    lines.push(format!("{label}: {}", said.join("; ")));
                }
            }
        }
        if let Some(imagery) = sentence(tokens.pointer("/imagery/summary").and_then(Value::as_str))
        {
            lines.push(format!("Imagery: {imagery}"));
        }
        Ok(ToolResult::with_structured(
            lines.join("\n"),
            json!({
                "workspace_id": workspace_id,
                "resolved_from": answer.data.get("resolved_from"),
                "kit": {
                    "id": kit.get("id"),
                    "name": kit.get("name"),
                    "description": kit.get("description"),
                    "tokens": tokens,
                },
            }),
        ))
    }

    /// The voices plan and revise take, found by name, accent or style.
    async fn voices(&self, input: &StudioInput) -> Result<ToolResult> {
        let (workspace_id, _) = self.scope(input).await?;
        let search = input
            .query
            .as_deref()
            .or(input.prompt.as_deref())
            .map(str::trim)
            .unwrap_or("");
        if search.chars().count() > forms::MAX_VOICE_CHARS {
            return Err(Error::Validation(format!(
                "query: a voice's name, accent or style, up to {} characters.",
                forms::MAX_VOICE_CHARS
            )));
        }
        let limit = input.limit.unwrap_or(20).clamp(1, 50);
        let answer = self
            .create()
            .voices(workspace_id, search, limit)
            .await
            .map_err(unreachable)?;
        self.note_offer(answer.status).await;
        if !answer.is_success() {
            return Ok(ToolResult::error(refusal(&answer, Subject::Other)));
        }
        let voices = answer
            .data
            .get("voices")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let note = answer.data.get("note").and_then(Value::as_str);
        let mut lines = Vec::new();
        if voices.is_empty() {
            lines.push(if search.is_empty() {
                "No voices could be listed just now.".to_string()
            } else {
                format!("No voice fits “{search}”. Try another name, an accent or a style, or leave query out to list them.")
            });
        } else {
            lines.push(if search.is_empty() {
                "Voices:".to_string()
            } else {
                format!("Voices for “{search}”:")
            });
            lines.extend(forms::voices_lines(&voices));
            lines.push(String::new());
            lines.push("Pass one as voice on plan or revise: its key or id (an id is exact), or its name. The plan locks it for every piece that speaks.".to_string());
        }
        if let Some(note) = note.filter(|n| !n.trim().is_empty()) {
            lines.push(note.trim().to_string());
        }
        Ok(ToolResult::with_structured(
            lines.join("\n"),
            json!({"workspace_id": workspace_id, "query": search, "voices": voices}),
        ))
    }

    async fn products(&self, input: &StudioInput) -> Result<ToolResult> {
        let (workspace_id, _) = self.scope(input).await?;
        let answer = self
            .create()
            .products(workspace_id)
            .await
            .map_err(unreachable)?;
        self.note_offer(answer.status).await;
        if !answer.is_success() {
            return Ok(ToolResult::error(refusal(&answer, Subject::Product)));
        }
        let products = answer.data.as_array().cloned().unwrap_or_default();
        if products.is_empty() {
            return Ok(ToolResult::with_structured(
                "No product is connected in this workspace. Product explainers are filmed from a connected, mapped product: connect one in ContextStudio (Products) first.".to_string(),
                json!({"workspace_id": workspace_id, "products": []}),
            ));
        }
        let mut lines = vec!["Connected products (explainers are filmed from these):".to_string()];
        let mut listed = Vec::new();
        for product in &products {
            let id = product.get("id").and_then(Value::as_str).unwrap_or("");
            let name = product
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("A product");
            let ready = product.get("ready").and_then(Value::as_bool) == Some(true);
            let acts = product
                .pointer("/guardrails/actions")
                .and_then(Value::as_str)
                == Some("demo_account");
            let map = match self.create().current_map(workspace_id, id).await {
                Ok(answer) if answer.is_success() => {
                    answer.data.get("map").cloned().or(Some(answer.data))
                }
                _ => None,
            };
            let visible = |key: &str| -> Vec<String> {
                map.as_ref()
                    .and_then(|m| m.get(key))
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter(|i| i.get("hidden").and_then(Value::as_bool) != Some(true))
                            .filter_map(|i| {
                                i.get("name").and_then(Value::as_str).map(str::to_string)
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            };
            let screens = visible("screens");
            let flows = visible("flows");
            let version = map
                .as_ref()
                .and_then(|m| m.get("version"))
                .and_then(Value::as_i64);
            lines.push(format!(
                "- {name} ({}): {}",
                product
                    .get("startUrl")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                match version {
                    Some(v) =>
                        format!("map v{v}, {} screens, {} flows", screens.len(), flows.len()),
                    None => "not mapped yet".to_string(),
                }
            ));
            if !ready {
                lines.push(
                    "  It can't sign in right now: fix its sign-in in ContextStudio.".to_string(),
                );
            }
            if acts {
                lines.push(
                    "  Takes may act in its demo account (reset after each take).".to_string(),
                );
            }
            if !screens.is_empty() {
                lines.push(format!("  Screens: {}", clip(&screens.join(", "), 400)));
            }
            if !flows.is_empty() {
                lines.push(format!("  Flows: {}", clip(&flows.join(", "), 300)));
            }
            listed.push(json!({
                "id": id,
                "name": name,
                "start_url": product.get("startUrl"),
                "ready": ready,
                "acts_in_demo_account": acts,
                "map_version": version,
                "screens": screens,
                "flows": flows,
            }));
        }
        lines.push("Ask plan for an explainer of something in a product (\"a 30-second explainer of how decisions are recorded\") and it is filmed from the real product.".to_string());
        Ok(ToolResult::with_structured(
            lines.join("\n"),
            json!({"workspace_id": workspace_id, "products": listed}),
        ))
    }
}

/// "Walkthrough Sting and Brand Board", from a quote's or a making's plan.
fn plan_titles(holder: &Value) -> String {
    let titles: Vec<String> = holder
        .pointer("/plan/pieces")
        .and_then(Value::as_array)
        .map(|pieces| {
            pieces
                .iter()
                .filter_map(|p| p.get("title").and_then(Value::as_str))
                .map(|t| format!("“{t}”"))
                .collect()
        })
        .unwrap_or_default();
    match titles.len() {
        0 => "this plan".to_string(),
        1 => titles[0].clone(),
        n => format!("{} and {}", titles[..n - 1].join(", "), titles[n - 1]),
    }
}

/// What was read, one line each, at most `max`.
fn read_lines(read: Option<&Value>, max: usize) -> Vec<String> {
    let Some(items) = read
        .and_then(|r| r.get("context"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut lines: Vec<String> = items
        .iter()
        .take(max)
        .filter_map(|item| {
            let what = item.get("what").and_then(Value::as_str)?;
            Some(format!("- {}", clip(what, 140)))
        })
        .collect();
    if items.len() > max {
        lines.push(format!("- and {} more", items.len() - max));
    }
    lines
}

/// Why a plan can't start from a made image or sound as asked, or `None` when it can.
fn from_problem(
    mode: forms::Mode,
    medium: &str,
    piece: &Value,
    title: &str,
    sizes: &[&forms::Size],
    voice: Option<&str>,
) -> Option<String> {
    let form = piece
        .get("form")
        .and_then(Value::as_str)
        .and_then(forms::find_form);
    if medium == "sound" && (mode == forms::Mode::Resize || !sizes.is_empty()) {
        return Some(format!(
            "Only an image can be resized; “{title}” is a sound. Ask for a variation, or a revision with a change."
        ));
    }
    if medium == "image" && voice.is_some() {
        return Some(format!(
            "“{title}” is an image: voice is for a sound that speaks."
        ));
    }
    if let Some(form) = form.filter(|f| f.print) {
        if mode == forms::Mode::Resize || !sizes.is_empty() {
            return Some(format!(
                "“{title}” is a {}: a printed sheet keeps its paper size and print PDF, so it can't be resized. Ask for a revision with a change, or plan a social-set from it.",
                form.label.to_lowercase()
            ));
        }
    }
    None
}

/// Prefer the made piece's lock, then its planned lock.
fn locked_revision_voice_name<'a>(
    piece: &'a words::PieceProgress,
    plan_voice: Option<&'a Value>,
) -> Option<&'a str> {
    let made = piece.made.as_ref();
    let planned = &piece.piece;
    // Create projects a narrator or speaking step onto the piece's public `voice`
    // when the plan has a lock. A narrated product explainer also exposes `film`.
    let plan_voice =
        plan_voice.filter(|_| planned["voice"].is_object() || planned["film"].is_object());
    let voice = [
        made.and_then(|m| m.pointer("/placard/voice")),
        made.and_then(|m| m.get("voice")),
        planned.get("voice"),
        plan_voice,
    ]
    .into_iter()
    .flatten()
    .find(|voice| voice["locked"].as_bool() == Some(true))?;
    Some(
        ["name", "key", "voiceId"]
            .into_iter()
            .filter_map(|field| voice[field].as_str())
            .find(|label| !label.trim().is_empty())
            .unwrap_or("the original voice"),
    )
}

/// The prompt for another like a made piece (the web studio's "make another like this"):
/// the earlier ask, then which piece to make again and the change.
fn another_like_this(earlier: &str, change: &str, piece: &Value) -> String {
    let what = change.trim().trim_end_matches(['.', ' ']);
    let title = piece
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("piece");
    let which = format!(
        "another “{title}” ({}), like the one made before",
        piece_facts(piece).to_lowercase()
    );
    let tail = format!(
        "\n\nNow make one more piece: {which}.{}",
        if what.is_empty() {
            String::new()
        } else {
            format!(" This time: {what}.")
        }
    );
    let room = MAX_PROMPT_CHARS.saturating_sub(tail.chars().count());
    let ask = earlier.trim();
    let ask = if ask.chars().count() > room {
        let cut: String = ask.chars().take(room.saturating_sub(1)).collect();
        format!("{}…", cut.trim_end())
    } else {
        ask.to_string()
    };
    format!("{ask}{tail}")
}

/// The prompt for a piece that wasn't made (failed or stopped): the earlier ask, then that
/// piece alone, with the change.
fn this_one_again(earlier: &str, change: &str, piece: &Value) -> String {
    let what = change.trim().trim_end_matches(['.', ' ']);
    let title = piece
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("piece");
    let tail = format!(
        "\n\nNow make only this piece, which wasn't made before: “{title}” ({}).{}",
        piece_facts(piece).to_lowercase(),
        if what.is_empty() {
            String::new()
        } else {
            format!(" This time: {what}.")
        }
    );
    let room = MAX_PROMPT_CHARS.saturating_sub(tail.chars().count());
    let ask = earlier.trim();
    let ask = if ask.chars().count() > room {
        let cut: String = ask.chars().take(room.saturating_sub(1)).collect();
        format!("{}…", cut.trim_end())
    } else {
        ask.to_string()
    };
    format!("{ask}{tail}")
}

/// A piece named by its index (0-based, as Create numbers them) or its id.
#[derive(Debug, Clone, PartialEq)]
enum PieceSelector {
    Index(i64),
    Id(String),
}

impl PieceSelector {
    fn matches(&self, piece: &Value) -> bool {
        match self {
            Self::Index(index) => piece.get("index").and_then(Value::as_i64) == Some(*index),
            Self::Id(id) => piece.get("id").and_then(Value::as_str) == Some(id.as_str()),
        }
    }
}

fn piece_selector(value: &Value) -> Option<PieceSelector> {
    match value {
        Value::Number(n) => n.as_i64().map(PieceSelector::Index),
        Value::String(s) => {
            let s = s.trim();
            if s.is_empty() {
                None
            } else if let Ok(index) = s.parse::<i64>() {
                Some(PieceSelector::Index(index))
            } else {
                Some(PieceSelector::Id(s.to_string()))
            }
        }
        _ => None,
    }
}

fn parse_id(raw: &str, field: &str) -> Result<Uuid> {
    Uuid::parse_str(raw.trim()).map_err(|_| Error::Validation(format!("{field} is not an id")))
}

/// The agent's context as Create's notes (`[{title, text}]`), cut to fit Create's bounds,
/// and what was cut, said plainly.
fn notes_from(context: Option<&Value>) -> Result<(Vec<Value>, Vec<String>)> {
    let raw: Vec<(String, String)> = match context {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(text)) => vec![(String::new(), text.clone())],
        Some(Value::Object(map)) => vec![note_of(map)],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some((String::new(), text.clone())),
                Value::Object(map) => Some(note_of(map)),
                _ => None,
            })
            .collect(),
        Some(_) => {
            return Err(Error::Validation(
                "context is [{title, text}] or one string".to_string(),
            ))
        }
    };
    let mut said = Vec::new();
    let mut notes = Vec::new();
    let mut total = 0;
    let given = raw
        .iter()
        .filter(|(_, text)| !text.trim().is_empty())
        .count();
    if given > MAX_NOTES {
        said.push(format!(
            "Only the first {MAX_NOTES} notes of context were sent ({given} were given)."
        ));
    }
    for (title, text) in raw
        .into_iter()
        .filter(|(_, text)| !text.trim().is_empty())
        .take(MAX_NOTES)
    {
        let text = text
            .replace("\r\n", "\n")
            .chars()
            .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
            .collect::<String>();
        let text = text.trim();
        let room = MAX_NOTE_CHARS.min(MAX_NOTES_CHARS.saturating_sub(total));
        if room == 0 {
            said.push(
                "Some context was left out: the notes can hold 12,000 characters in all."
                    .to_string(),
            );
            break;
        }
        let text: String = if text.chars().count() > room {
            said.push(format!(
                "A note of context was cut to {room} characters to fit."
            ));
            text.chars().take(room).collect()
        } else {
            text.to_string()
        };
        total += text.chars().count();
        let title: String = title
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_NOTE_TITLE_CHARS)
            .collect();
        notes.push(json!({ "title": title, "text": text }));
    }
    Ok((notes, said))
}

fn note_of(map: &Map<String, Value>) -> (String, String) {
    let title = map
        .get("title")
        .or_else(|| map.get("what"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let text = map
        .get("text")
        .or_else(|| map.get("detail"))
        .or_else(|| map.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    (title, text)
}

/// Refuse a file that is sent to nobody: one that holds credentials by its name or folder, and
/// one a link in a checkout leads out to. The name the caller gave says neither.
fn refuse_withheld_file(path: &std::path::Path) -> Result<()> {
    let reason = mcp_client::secret_path_rejection_reason(path, &mcp_client::CREDENTIAL_DIR_NAMES)
        .or_else(|| {
            mcp_client::path_inside::leaves_checkout(path, None)
                .then(|| "it is a link that leads out of its checkout".to_string())
        });
    match reason {
        Some(reason) => Err(Error::Validation(format!(
            "{} is not read: {reason}.",
            path.display()
        ))),
        None => Ok(()),
    }
}

#[async_trait]
impl ToolHandler for StudioTool {
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let input: StudioInput =
            serde_json::from_value(input).map_err(|e| Error::Validation(e.to_string()))?;
        let action = input.action.trim().to_lowercase();
        match action.as_str() {
            "plan" => self.plan(&input).await,
            "make" => self.make(&input).await,
            "status" => self.status(&input).await,
            "result" => self.result(&input).await,
            "revise" => self.revise(&input).await,
            "stop" => self.stop(&input).await,
            "library" => self.library(&input).await,
            "brand" => self.brand(&input).await,
            "products" => self.products(&input).await,
            "voices" => self.voices(&input).await,
            email_sequences::SEQUENCES_ACTION => self.email_sequences(&input).await,
            // The registry routes irreversible email actions through the delete tool.
            email
                if email::EMAIL_ACTIONS.contains(&email)
                    || crate::domains::destructive::separated(TOOL_NAME, email).is_some() =>
            {
                self.email(email, &input).await
            }
            _ => Err(Error::Validation(format!(
                "Unknown action: {}. Available actions: {}",
                action,
                VALID_ACTIONS.join(", ")
            ))),
        }
    }

    fn metadata(&self) -> &ToolMetadata {
        static METADATA: OnceLock<ToolMetadata> = OnceLock::new();
        METADATA.get_or_init(|| ToolMetadata {
            name: TOOL_NAME.to_string(),
            title: "ContextStudio".to_string(),
            description: DESCRIPTION.to_string(),
            category: ToolCategory::Ai,
            annotations: ToolAnnotations::destructive(),
            is_pro: false,
            required_tier: None,
        })
    }

    fn input_schema(&self) -> Value {
        input_schema()
    }
}

/// What `action` says where `help` is not listed (the ContextStudio connector,
/// router mode): the whole reference, because nothing else shows it.
pub fn action_with_manual() -> String {
    crate::schema::with_full_reference("Action to perform", TOOL_REFERENCE)
}

/// The tool's input schema.
pub(crate) fn input_schema() -> Value {
    SchemaBuilder::new()
        .description("ContextStudio making")
        .string_enum(
            "action",
            &crate::schema::with_reference_topic(
                "Action to perform. email_draft takes the request as the person said it: the studio does the research, so search nothing first. Resend is connected in the studio: never ask for or pass an API key",
                TOOL_NAME,
            ),
            VALID_ACTIONS,
            true,
        )
        .string(
            "prompt",
            "What is needed, in plain words: what it is for and who will see it (plan, email_draft). Never name a model.",
            false,
        )
        .property(
            "context",
            json!({
                "type": "array",
                "description": "What you know that the workspace may not, for the producer (plan, revise): the change you just made, release notes, the doc you have open. At most 4 notes of 6000 characters.",
                "items": {
                    "type": "object",
                    "properties": {
                        "title": {"type": "string", "description": "What the note is, e.g. \"The diff\""},
                        "text": {"type": "string", "description": "The note itself"}
                    },
                    "required": ["text"]
                }
            }),
            false,
        )
        .property(
            "attachments",
            json!({
                "type": "array",
                "description": "Images the making reads (plan): a local PNG, JPEG or WebP path (stdio only) or a content_id, each with a role.",
                "items": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "A local image file"},
                        "content_id": {"type": "string", "description": "An image already in the workspace"},
                        "role": {"type": "string", "enum": ["subject", "product", "style", "logo"], "description": "What the image is for (default subject)"}
                    }
                }
            }),
            false,
        )
        .uuid("plan_id", "The plan (plan returns it; make takes it)", false)
        .uuid("make_id", "The making (make returns it; status, result, revise, stop take it; default: the latest)", false)
        .boolean(
            "links",
            "result: true only when the person asks for download links. Without it the result names each file and its library item, with no links: signed links expire and give anyone who sees them the file",
            false,
        )
        .integer(
            "accepted_price_credits",
            "The price the person accepted (make), at least the plan's price: pass it once they agree",
            false,
        )
        .string("piece", "A piece of the making, by index (0-based) or id (result, revise)", false)
        .string(
            "change",
            "What to do differently (revise): for a revision, the change itself (\"warmer light, no people\"); optional for a variation or a resize. For email_revise, the change to the draft in plain words (\"shorter subject\")",
            false,
        )
        .string_enum("form", &forms::form_description(), &forms::form_ids(), false)
        .property("sizes", forms::sizes_schema(), false)
        .string("voice", &forms::voice_description(), false)
        .string_enum(
            "mode",
            "How revise starts from a made image or sound: variation (more like it), revision (it, changed as change says) or resize (an image in new sizes; pass sizes). Default: revision with a change, resize with only sizes, else variation.",
            forms::MODES,
            false,
        )
        .integer(
            "wait_seconds",
            "How long to wait: plan (default 90, up to 100), status (default 50, up to 100)",
            false,
        )
        .integer("limit", "How many makings (library), voices (voices), campaigns (email_campaigns), contacts (email_contacts) or suppressions (email_unsubscribes), at most 50", false)
        .uuid("campaign_id", "The campaign ID returned by email_draft or email_campaigns. Only email_revise, email_preview, and email_test default to the newest draft when it is omitted.", false)
        .uuid("sequence_id", "The email sequence (email_sequences lists them; with it, email_sequences shows that one)", false)
        .integer("step", "An email's number in the sequence, 1 is the first (email_sequences with sequence_id): reads that email's text", false)
        .uuid("audience_id", "An audience (email_audiences lists them): for email_draft, email_templates use, email_send, email_audiences update, email_contacts (list, add, import_preview, import) or email_segments (list, preview, create)", false)
        .uuid("segment_id", "A segment of the audience (email_draft, email_templates use, email_send), or the segment to change (email_segments update)", false)
        .property(
            "rules",
            json!({
                "type": "object",
                "description": "Who of an audience a segment picks out (email_segments preview, create, update)",
                "properties": {
                    "match": {"type": "string", "enum": ["all", "any"], "description": "Whether every condition must hold, or any one"},
                    "conditions": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "field": {"type": "string", "description": "tag, attribute, email, first_name, last_name, consented_at, created_at or engagement"},
                                "key": {"type": "string", "description": "Which attribute (field attribute only)"},
                                "op": {"type": "string", "description": "The comparison the field takes, e.g. has, is, contains, ends_with, before, opened_within"},
                                "value": {"type": "string", "description": "What to compare with: a tag, a text, a date 2026-01-31 or a number of days"}
                            },
                            "required": ["field", "op"]
                        }
                    }
                },
                "required": ["match", "conditions"]
            }),
            false,
        )
        .string("confirm_review", "Return the confirm_with value from a send, resume or CSV import review to check the details the person approved.", false)
        .string("send_at", "When email_send sends: \"now\" (default) or a local time like 2026-11-02T09:00, read in time_zone", false)
        .string("time_zone", "The person's IANA time zone for send_at, e.g. Europe/London (email_send)", false)
        .integer(
            "confirm_recipients",
            "The recipient count the person agreed to send to (email_send): pass it once they agree",
            false,
        )
        .property(
            "to",
            json!({
                "description": "Test recipients (email_test): the person's own address (the default) or Resend's test addresses, at most 5",
                "anyOf": [
                    {"type": "string"},
                    {"type": "array", "items": {"type": "string"}}
                ]
            }),
            false,
        )
        .string("status", "Only campaigns with this status (email_campaigns): draft, scheduled, testing, sending, paused, sent, cancelled or failed; or contacts that are subscribed or suppressed (email_contacts)", false)
        .integer("days", "How many days of trends (email_report without campaign_id, 7 to 365), of the unsubscribe report (email_unsubscribes, 1 to 365) or of a sequence's numbers (email_sequences, 1 to 365), default 30; or of webhook deliveries (email_diagnostics, 1 to 30, default 7)", false)
        .integer("variant", "An A/B test's subject to preview or test (email_preview, email_test): 0 (A, the campaign's own), 1 (B) or 2 (C)", false)
        .string("subject", "A new subject for a draft (email_revise), up to 200 characters", false)
        .string("preheader", "A new preview line for a draft (email_revise), up to 200 characters", false)
        .string_enum(
            "operation",
            "What an action with operations does: email_audiences (list, create, update), email_contacts (list, add, update, import_preview, import, unsubscribe), email_segments (list, preview, create, update), email_unsubscribes (list, add, remove, report), email_templates (list, get, save, use, update), email_ab (show, set, clear), email_connection (show, refresh); default list, or show",
            &["list", "add", "remove", "unsubscribe", "create", "update", "import_preview", "import", "preview", "report", "get", "save", "use", "show", "set", "clear", "refresh"],
            false,
        )
        .string("name", "What an audience, a segment or a template is called (create, update, email_templates save), or the new draft's name (email_templates use); up to 80 characters", false)
        .string_enum(
            "purpose",
            "What an audience is for (email_audiences create, update): test (the team's own proofs) or production (the people a real send reaches). The person says which",
            &["test", "production"],
            false,
        )
        .string("description", "What an audience or a template is, in a sentence (email_audiences create, update; email_templates save, update); an empty string clears it", false)
        .string("template_id", "A template (email_templates lists them): a UUID, or a built-in's id like builtin:announcement", false)
        .property(
            "subjects",
            json!({
                "type": "array",
                "items": {"type": "string"},
                "description": "The 2 or 3 subject lines an A/B test tries (email_ab set), A first: A becomes the email's own subject"
            }),
            false,
        )
        .integer("split", "The percent of recipients the subjects are tried on (email_ab set), 10 to 50; default 20", false)
        .integer("decide_after", "The hours before the winning subject goes to the rest (email_ab set), 1 to 72; default 4", false)
        .string_enum("metric", "What picks the winning subject (email_ab set); default opens", &["opens", "clicks"], false)
        .uuid("contact_id", "A contact, in place of its email (email_contacts update)", false)
        .string("first_name", "A contact's first name to set (email_contacts update); an empty string clears it", false)
        .string("last_name", "A contact's last name to set (email_contacts update); an empty string clears it", false)
        .property(
            "tags",
            json!({
                "type": "array",
                "items": {"type": "string"},
                "description": "A contact's tags, the whole new list (email_contacts update), or tags for every imported row (email_contacts import_preview, import)"
            }),
            false,
        )
        .property(
            "add_to",
            json!({
                "type": "array",
                "items": {"type": "string"},
                "description": "Audience ids to put the contact in (email_contacts update by email or contact_id)"
            }),
            false,
        )
        .property(
            "remove_from",
            json!({
                "type": "array",
                "items": {"type": "string"},
                "description": "Audience ids to take the contact out of (email_contacts update by email or contact_id)"
            }),
            false,
        )
        .string("csv", "A CSV file's text, header row first, at most 5 MB (email_contacts import_preview, import)", false)
        .string("csv_path", "A local .csv, .tsv or .txt file in place of csv (email_contacts import_preview, import); only a local binary reads it", false)
        .integer(
            "confirm_remaining",
            "How many people still wait for a paused send, as the person agreed to resume it (email_resume): pass it once they agree",
            false,
        )
        .integer(
            "confirm_rows",
            "The eligible count the person agreed to import (email_contacts import): the import_preview's; pass it once they agree",
            false,
        )
        .string("email", "The address an operation is about (email_contacts update or unsubscribe, email_unsubscribes remove), or one to add", false)
        .property(
            "contacts",
            json!({
                "description": "Who to add (email_contacts add, email_unsubscribes add): addresses, or objects with email, first_name, last_name and tags; at most 100",
                "anyOf": [
                    {"type": "string"},
                    {"type": "array", "items": {"anyOf": [
                        {"type": "string"},
                        {"type": "object", "properties": {
                            "email": {"type": "string"},
                            "first_name": {"type": "string"},
                            "last_name": {"type": "string"},
                            "tags": {"type": "array", "items": {"type": "string"}}
                        }, "required": ["email"]}
                    ]}}
                ]
            }),
            false,
        )
        .string_enum(
            "consent_source",
            "How added or imported contacts agreed to hear from the team (email_contacts add, import_preview, import): manual (the person added them), form or api",
            &["manual", "form", "api"],
            false,
        )
        .string("consent_note", "Where added or imported contacts agreed to hear from the team (email_contacts add, import_preview, import), e.g. \"Signed up at the Spring market\"", false)
        .string("query", "Search words: a voice's name, accent or style (voices), or part of an address or name (email_contacts, email_unsubscribes)", false)
        .string_enum(
            "reason",
            "Only suppressions with this reason (email_unsubscribes)",
            &["unsubscribed", "bounced", "complained", "manual"],
            false,
        )
        .string("note", "Why, kept with a suppression change (email_unsubscribes add or remove, email_contacts unsubscribe)", false)
        .string("confirm_suppression_id", "The suppression row returned in confirm_with for a bounce or manual suppression.", false)
        .string("confirm_email", "The address the person agreed to take off the suppression list (email_unsubscribes remove): pass it once they agree", false)
        .uuid("workspace_id", "Workspace (defaults to the session's)", false)
        .uuid("project_id", "Project (defaults to the session's)", false)
        .build()
}

// ---------------------------------------------------------------------------------------
// Listing: shown only to callers ContextStudio is offered to
// ---------------------------------------------------------------------------------------

/// Whether `studio` is listed for the current caller.
pub async fn listed(gate: &StudioGate, client: &ContextStreamClient, budget: Duration) -> bool {
    match crate::domains::slipstream::caller_identity(client).await {
        Some(identity) => gate.offered(client, &identity, budget).await,
        None => false,
    }
}

/// Read the catalog for the current caller in the background, so the tools/list after an
/// initialize finds it ready.
pub fn prefetch(gate: Arc<StudioGate>, client: ContextStreamClient) {
    mcp_client::spawn_with_task_context(async move {
        listed(&gate, &client, Duration::from_secs(10)).await;
    });
}

/// Register the studio tool.
pub fn register_studio_tools(
    registry: &mut crate::registry::ToolRegistry,
    client: ContextStreamClient,
    session: Arc<SessionManager>,
) {
    registry.register(
        TOOL_NAME,
        Arc::new(StudioTool::new(client, session, StudioGate::global())),
    );
}

#[cfg(test)]
mod email_tests;
#[cfg(test)]
mod tests;
