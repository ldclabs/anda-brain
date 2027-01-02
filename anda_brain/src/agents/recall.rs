use anda_core::{
    Agent, AgentContext, AgentOutput, BoxError, CompletionRequest, Document, FunctionDefinition,
    Json, Message, ModelEffort, Resource, StateFeatures, Tool, ToolEffect, ToolOutput,
    estimate_tokens,
};
use anda_db::collection::Collection;
use anda_engine::{
    context::{AgentCtx, BaseCtx},
    extension::note::try_load_notes,
    local_date_hour,
    memory::{
        Conversation, ConversationRef, ConversationStatus, Conversations, KipArgs,
        MemoryManagement, MemoryReadonly, READONLY_FUNCTION_DEFINITION,
    },
    unix_ms,
};
use parking_lot::RwLock;
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::VecDeque,
    sync::{Arc, LazyLock},
    time::Duration,
};
use tokio::time::timeout;

use anda_kip::{KipError, KipErrorCode, Response};

use crate::kip;

use super::{BrainHook, RunnerHistory, SELF_USER_ID, kip_output, push_completed_history};
use crate::types::{MemoryPolicy, RecallInput};
mod budgeted;
#[cfg(feature = "wiki")]
use crate::wiki::{WikiReadTool, WikiSearchTool};

const RECALL_CONTEXT_TIMEOUT: Duration = Duration::from_secs(5);
const RECALL_TOTAL_TIMEOUT: Duration = Duration::from_secs(180);
/// Fallback model-turn cap, used when the space has no policy of its own.
/// Equal to `MemoryPolicy::default_recall_max_rounds`, so an unset policy is
/// not a behavior change.
const RECALL_MAX_MODEL_TURNS: usize = 7;
const RECALL_HISTORY_LIMIT: usize = 1;
pub const READONLY_KIP_TIMEOUT: Duration = Duration::from_secs(15);

pub static FUNCTION_DEFINITION: LazyLock<FunctionDefinition> = LazyLock::new(|| {
    serde_json::from_value(json!({
        "name": "recall_memory",
        "description": "Recall information from the assistant's long-term memory (the Cognitive Nexus owned by $self). Use only for information that is not already present in the active conversation. Do not call for facts just mentioned, just submitted to formation, or otherwise available in current context; formation is asynchronous and fresh memories may take a minute or more to become searchable.",
        "parameters": {
            "type": "object",
            "properties": {
            "budget": {
                "type": ["object", "null"],
                "description": "Optional hard-budget memory packet mode. The host returns selected authorized items and coverage, not a free-form answer. A Space policy may enforce tighter limits. Null preserves the policy/default behavior.",
                "properties": {
                    "tokenizer": {"type":"string","enum":[crate::recall_budget::TOKENIZER]},
                    "max_tokens": {"type":"integer","description":"Packet token limit, 1 to 65536 inclusive."},
                    "context_tokens": {"type":"integer","description":"Cumulative planning input token limit, 1 to 131072 inclusive."}
                },
                "required": ["tokenizer","max_tokens","context_tokens"],
                "additionalProperties": false
            },
            "query": {
                "type": "string",
                "description": "A natural language question about older or out-of-context memory. Be specific and include the subject, timeframe, and topic when known."
            },
            "context": {
                "type": [
                    "object",
                    "null"
                ],
                "description": "Optional current conversational context used only to disambiguate the query within $self's memory. Pass an object, not a JSON string. It does not change the memory owner.",
                "properties": {
                "counterparty": {
                    "type": [
                        "string",
                        "null"
                    ],
                    "description": "Preferred. Durable identifier of the current external person or organization interacting with the business agent. Useful for resolving implicit references such as 'the current user', 'they', or omitted subjects."
                },
                "agent": {
                    "type": [
                        "string",
                        "null"
                    ],
                    "description": "The identifier of the calling business agent, if applicable. Useful for provenance or caller-specific queries, but it does not change whose memory is searched."
                },
                "source": {
                    "type": [
                        "string",
                        "null"
                    ],
                    "description": "Identifier of the current source, thread, channel, or app context. Useful when the query refers to a previous discussion in the same place."
                },
                "topic": {
                    "type": [
                        "string",
                        "null"
                    ],
                    "description": "The topic of the current conversation, to help disambiguate the query."
                }
                },
                "required": [
                    "counterparty",
                    "agent",
                    "source",
                    "topic"
                ],
                "additionalProperties": false
            }
            },
            "required": ["query", "context", "budget"],
            "additionalProperties": false
        },
        "strict": true
        })).unwrap()
});

#[derive(Clone)]
pub struct TimedMemoryReadonly {
    product_control: Option<Arc<crate::product::control::Control>>,
    memory: Arc<MemoryManagement>,
    timeout: Duration,
    clock: Arc<crate::runtime::BusinessClock>,
    #[cfg(feature = "autonomous")]
    attention: Option<Arc<crate::attention::AttentionRuntime>>,
}

impl TimedMemoryReadonly {
    pub(crate) fn with_product_control(
        mut self,
        control: Arc<crate::product::control::Control>,
    ) -> Self {
        self.product_control = Some(control);
        self
    }
    pub fn new(memory: Arc<MemoryManagement>) -> Self {
        Self {
            memory,
            product_control: None,
            timeout: READONLY_KIP_TIMEOUT,
            clock: Arc::new(crate::runtime::BusinessClock::default()),
            #[cfg(feature = "autonomous")]
            attention: None,
        }
    }
    pub(crate) fn with_clock(mut self, clock: Arc<crate::runtime::BusinessClock>) -> Self {
        self.clock = clock;
        self
    }
    #[cfg(feature = "autonomous")]
    pub(crate) fn with_attention(
        mut self,
        attention: Arc<crate::attention::AttentionRuntime>,
    ) -> Self {
        self.attention = Some(attention);
        self
    }
}

impl Tool<BaseCtx> for TimedMemoryReadonly {
    type Args = KipArgs;
    type Output = Response;

    fn name(&self) -> String {
        MemoryReadonly::NAME.to_string()
    }

    fn description(&self) -> String {
        READONLY_FUNCTION_DEFINITION.description.clone()
    }

    fn definition(&self) -> FunctionDefinition {
        // The definition `anda_kip` ships with the protocol it describes, so
        // the tool the model is shown and the envelope the engine executes stay
        // in step across protocol revisions.
        READONLY_FUNCTION_DEFINITION.clone()
    }

    fn effect(&self, _args: &Json) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    async fn call(
        &self,
        ctx: BaseCtx,
        args: Self::Args,
        _resources: Vec<Resource>,
    ) -> Result<ToolOutput<Self::Output>, BoxError> {
        let mut request = match args.into_readonly_request() {
            Ok(request) => request,
            Err(err) => return Ok(kip_output(Response::from(err))),
        };
        let mut commands = match request.parse_operations() {
            Ok(commands) => commands,
            Err(err) => {
                return Ok(kip_output(
                    Response::from(err).with_request_id(request.request_id.clone()),
                ));
            }
        };
        let _guard = if let Some(control) = &self.product_control {
            let guard = control.gate.read().await;
            control.check(&ctx)?;
            if control.epoch() > 0 {
                control.current_commands(&request, &commands)?;
            }
            Some(guard)
        } else {
            None
        };
        self.clock.bind_read_commands(&mut request, &mut commands);
        let nexus = self.memory.nexus();
        let res = match timeout(
            self.timeout,
            kip::execute_readonly_commands(nexus.as_ref(), &request, &commands),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => Response::failed(KipError::new(
                KipErrorCode::ExecutionTimeout,
                format!(
                    "read-only KIP execution timed out after {} seconds; memory is busy, retry later",
                    self.timeout.as_secs()
                ),
            )),
        };

        #[cfg(feature = "autonomous")]
        if let Some(attention) = &self.attention {
            attention.notice_read(&request, &res);
        }
        Ok(kip_output(res))
    }
}

/// Reads the owning space's current [`MemoryPolicy`].
///
/// A closure rather than a stored snapshot: `update_space` can change the
/// policy while the agent is alive, and a cap read once at construction is a
/// cap that quietly ignores the operator who raised it.
pub type MemoryPolicyReader = Arc<dyn Fn() -> MemoryPolicy + Send + Sync>;

#[derive(Clone)]
pub struct RecallAgent {
    product_control: Option<Arc<crate::product::control::Control>>,
    #[cfg(feature = "autonomous")]
    utility: Option<std::sync::Weak<crate::consequence::utility::UtilityRuntime>>,
    #[cfg(feature = "autonomous")]
    receipts: Option<Arc<crate::recall_receipt::RecallReceipts>>,
    #[cfg(feature = "wiki")]
    wiki: Option<Arc<crate::wiki::WikiService>>,
    prompt: Arc<str>,
    pub conversations: Conversations,
    /// The collection backing `conversations`. `Conversations` wraps document
    /// access only, so cursor paging in `Space::list_conversations` goes
    /// through this handle.
    pub conversations_collection: Arc<Collection>,
    memory: Arc<MemoryManagement>,
    hook: Arc<dyn BrainHook>,
    /// Recall passes can still persist tool replies that forget cannot see yet.
    active: tokio_util::task::TaskTracker,
    history: Arc<RwLock<VecDeque<Document>>>,
    max_input_tokens: usize,
    policy: MemoryPolicyReader,
    clock: Arc<crate::runtime::BusinessClock>,
    primer_cache: Arc<super::PrimerCache>,
    effort: Option<ModelEffort>,
}

impl RecallAgent {
    pub(crate) fn with_product_control(
        mut self,
        control: Arc<crate::product::control::Control>,
    ) -> Self {
        self.product_control = Some(control);
        self
    }
    pub const NAME: &'static str = "recall_memory";
    pub fn new(
        memory: Arc<MemoryManagement>,
        conversations: Conversations,
        conversations_collection: Arc<Collection>,
        hook: Arc<dyn BrainHook>,
        max_input_tokens: usize,
        policy: MemoryPolicyReader,
    ) -> Self {
        Self {
            product_control: None,
            prompt: super::prompts::active_prompt(super::prompts::PromptTarget::Recall),
            #[cfg(feature = "autonomous")]
            receipts: None,
            #[cfg(feature = "autonomous")]
            utility: None,
            #[cfg(feature = "wiki")]
            wiki: None,
            clock: Arc::new(crate::runtime::BusinessClock::default()),
            primer_cache: Arc::new(super::PrimerCache::default()),
            effort: Some(ModelEffort::Low),
            conversations,
            conversations_collection,
            memory,
            hook,
            active: Default::default(),
            history: Arc::new(RwLock::new(VecDeque::new())),
            max_input_tokens,
            policy,
        }
    }

    #[cfg(feature = "autonomous")]
    pub(crate) fn with_receipts(
        mut self,
        receipts: Arc<crate::recall_receipt::RecallReceipts>,
    ) -> Self {
        self.receipts = Some(receipts);
        self
    }
    #[cfg(feature = "autonomous")]
    pub(crate) fn with_utility(
        mut self,
        utility: std::sync::Weak<crate::consequence::utility::UtilityRuntime>,
    ) -> Self {
        self.utility = Some(utility);
        self
    }

    #[cfg(feature = "wiki")]
    pub(crate) fn with_wiki(mut self, wiki: Arc<crate::wiki::WikiService>) -> Self {
        self.wiki = Some(wiki);
        self
    }

    /// The model-turn cap for one recall run.
    ///
    /// `recall_max_rounds` was declared as a policy knob and read by nothing;
    /// its default happens to equal the compiled fallback, so the gap was
    /// invisible until an operator raised it and nothing changed.
    ///
    /// `MemoryPolicy::validate` holds the field in `[1, 50]`, so a zero can
    /// only arrive from a stored policy that predates the check. Treating it
    /// as unset rather than as "no turns at all" keeps such a space answering
    /// recalls instead of failing every one of them instantly.
    fn max_model_turns(&self) -> usize {
        match (self.policy)().recall_max_rounds as usize {
            0 => RECALL_MAX_MODEL_TURNS,
            rounds => rounds,
        }
    }

    fn context_history(&self) -> Vec<Document> {
        super::context_history_docs(&self.history, self.product_control.as_ref())
    }

    pub(crate) fn with_prompt(mut self, prompt: Arc<str>) -> Self {
        self.prompt = prompt;
        self
    }

    pub(crate) fn with_clock(mut self, clock: Arc<crate::runtime::BusinessClock>) -> Self {
        self.clock = clock;
        self
    }

    pub(crate) fn with_primer_cache(mut self, cache: Arc<super::PrimerCache>) -> Self {
        self.primer_cache = cache;
        self
    }

    pub fn with_effort(mut self, effort: Option<ModelEffort>) -> Self {
        self.effort = effort;
        self
    }

    pub(crate) fn clear_history(&self) {
        self.history.write().clear();
    }

    pub(crate) fn is_processing(&self) -> bool {
        !self.active.is_empty()
    }

    pub async fn init(&self) -> Result<(), BoxError> {
        let (conversations, _) = self
            .conversations
            .list_conversations_by_user(&SELF_USER_ID, None, Some(3))
            .await?;
        // Only completed conversations belong in the model context, matching
        // the runtime push_completed_history behavior. The list is newest
        // first while the runtime queue runs oldest -> newest, so reverse it;
        // otherwise the next push_back would evict the newest entry first.
        let mut history: Vec<Conversation> = conversations
            .into_iter()
            .filter(|c| {
                c.status == ConversationStatus::Completed
                    && c._id
                        > self
                            .conversations_collection
                            .get_extension_as::<u64>("history_boundary")
                            .unwrap_or(0)
            })
            .take(RECALL_HISTORY_LIMIT)
            .collect();
        history.reverse();
        *self.history.write() = history.iter().map(super::history_document).collect();
        Ok(())
    }

    /// The Person Concept a counterparty handle keys, or `Json::Null`.
    ///
    /// The handle is the Concept's `key` — immutable Space-local identity —
    /// which is what Formation writes it under. Reading by `name` would resolve
    /// through a mutable display label and could match more than one Person.
    pub async fn get_counterparty(&self, counterparty: &str) -> Result<Json, BoxError> {
        let found = self
            .memory
            .query(
                super::PERSON_BY_KEY,
                Some(serde_json::Map::from_iter([(
                    "key".to_string(),
                    Json::from(counterparty),
                )])),
            )
            .await?;
        Ok(super::first_row(found))
    }

    async fn get_counterparty_with_timeout(&self, counterparty: Option<String>) -> Option<Json> {
        let counterparty = counterparty?;

        match timeout(RECALL_CONTEXT_TIMEOUT, self.get_counterparty(&counterparty)).await {
            Ok(Ok(info)) => Some(info),
            Ok(Err(err)) => {
                log::debug!(
                    target: "brain",
                    counterparty;
                    "recall counterparty profile not available: {err:?}"
                );
                None
            }
            Err(_) => {
                log::warn!(
                    target: "brain",
                    counterparty;
                    "recall counterparty profile lookup timed out"
                );
                None
            }
        }
    }

    async fn describe_primer_fresh(&self) -> Json {
        // Governance, trust and identity can change without a vocabulary publish.
        // PrimerCache keys on live Space seq, schema, self_concept, authority
        // and epistemic policy versions so any change invalidates immediately
        // while unchanged reads skip the 5-collection counts scan.
        match timeout(
            RECALL_CONTEXT_TIMEOUT,
            self.primer_cache.get_or_refresh(&self.memory),
        )
        .await
        {
            Ok(Ok(primer)) => primer,
            Ok(Err(err)) => {
                log::warn!(target: "brain", "recall primer not available: {err:?}");
                Json::default()
            }
            Err(_) => {
                log::warn!(target: "brain", "recall primer lookup timed out");
                Json::default()
            }
        }
    }

    /// Host-injected Recall notes. Recall holds no note tool, so it cannot
    /// page them and receives them whole. A store or decode failure, or a
    /// timeout, is an error and never reads as an empty store.
    async fn load_recall_notes(ctx: &AgentCtx) -> Result<Json, BoxError> {
        let notes = match timeout(RECALL_CONTEXT_TIMEOUT, try_load_notes(ctx)).await {
            Ok(notes) => notes,
            Err(_) => Err("recall notes lookup timed out".into()),
        };
        notes
            .and_then(|notes| Ok(serde_json::to_value(notes.items)?))
            .inspect_err(|err| log::warn!(target: "brain", "recall notes not available: {err:?}"))
    }

    async fn persist_conversation(&self, conversation: &Conversation) {
        super::persist_conversation_snapshot(
            &self.conversations_collection,
            "recall",
            conversation,
        )
        .await;
    }

    /// Reads the canonical budget recorded by budget mode. Unbudgeted raw or
    /// structured prompts return `None`.
    pub(crate) async fn conversation_budget(
        &self,
        conversation: u64,
    ) -> Result<Option<crate::recall_budget::RecallBudget>, BoxError> {
        let conversation = self.conversations.get_conversation(conversation).await?;
        let first = conversation
            .messages
            .first()
            .ok_or("recall conversation has no input message")?;
        let message = Message::deserialize(first)?;
        let prompt = message
            .content
            .iter()
            .find_map(|part| match part {
                anda_core::ContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .ok_or("recall conversation has no text input")?;
        Ok(RecallInput::parse_prompt(prompt)?.and_then(|input| input.budget))
    }

    async fn failed_output(
        &self,
        mut conversation: Conversation,
        reason: String,
        last_output: Option<AgentOutput>,
    ) -> AgentOutput {
        conversation.status = ConversationStatus::Failed;
        conversation.failed_reason = Some(reason.clone());
        conversation.updated_at = unix_ms();
        self.persist_conversation(&conversation).await;
        self.hook
            .on_conversation_end(Self::NAME, &conversation)
            .await;

        log::warn!(target: "brain", "recall failed: {reason}");

        let mut output = last_output.unwrap_or_default();
        output.usage = conversation.usage.clone();
        output.conversation = Some(conversation._id);
        #[cfg(feature = "autonomous")]
        if let Some(receipts) = &self.receipts
            && let Err(error) = receipts
                .issue_legacy(
                    conversation._id,
                    crate::assess::split_recall_meta(&output.content).0,
                    &conversation.messages,
                )
                .await
        {
            log::warn!(target:"brain","failed Recall delivery receipt unavailable: {error}");
        }
        // The transcript stays in the conversation the output names: a caller
        // reads the reason as text, and it may reach another model.
        output.failed_reason = Some(reason);
        output
    }
}

fn recall_time_remaining(started_at: u64) -> Option<Duration> {
    let elapsed = Duration::from_millis(unix_ms().saturating_sub(started_at));
    RECALL_TOTAL_TIMEOUT.checked_sub(elapsed)
}

/// Terminal failure modes of the recall runner loop, converted into a reason
/// string or propagated error at the single post-loop exit in [`Agent::run`].
enum RecallFailure {
    TurnLimit,
    Timeout,
    Runner(BoxError),
}

/// Implementation of the [`Agent`] trait for RecallAgent.
impl Agent<AgentCtx> for RecallAgent {
    /// Returns the agent's name identifier
    fn name(&self) -> String {
        Self::NAME.to_string()
    }

    /// Returns a description of the agent's purpose and capabilities.
    fn description(&self) -> String {
        FUNCTION_DEFINITION.description.clone()
    }

    fn definition(&self) -> FunctionDefinition {
        FUNCTION_DEFINITION.clone()
    }

    /// Returns a list of tool names that this agent depends on
    fn tool_dependencies(&self) -> Vec<String> {
        #[allow(unused_mut)]
        let mut tools = vec![
            MemoryReadonly::NAME.to_string(),
            crate::kip_reference::KipReferenceTool::NAME.to_string(),
        ];
        #[cfg(feature = "learning")]
        tools.push(crate::learning::recall::ProcedureStatusTool::NAME.to_string());
        #[cfg(feature = "wiki")]
        tools.extend([
            WikiSearchTool::NAME.to_string(),
            WikiReadTool::NAME.to_string(),
        ]);
        tools
    }

    async fn run(
        &self,
        ctx: AgentCtx,
        prompt: String, // RecallInput serialized as JSON string
        _resources: Vec<Resource>,
    ) -> Result<AgentOutput, BoxError> {
        if let Some(control) = &self.product_control {
            if !control.available() {
                return Err(crate::unavailable::Unavailable::MEMORY_CHANGE_PENDING.into());
            }
            ctx.base
                .set_state(crate::product::control::ProcessingEpoch(control.epoch()));
        }
        let base = ctx.base.clone();
        let _pass = self.active.token();
        let output = self.run_inner(ctx, prompt).await?;
        // Failed outputs can also contain prior reads in their diagnostic or
        // partial answer. Check every returned output after all async work.
        if let Some(control) = &self.product_control {
            control.check(&base)?;
        }
        Ok(output)
    }
}

impl RecallAgent {
    async fn run_inner(&self, ctx: AgentCtx, prompt: String) -> Result<AgentOutput, BoxError> {
        let budget_input = RecallInput::parse_prompt(&prompt)?;
        if let Some(budget) = crate::recall_budget::RecallBudget::resolve(
            (self.policy)().recall_budget.as_ref(),
            budget_input
                .as_ref()
                .and_then(|input| input.budget.as_ref()),
        )? {
            return self.run_budgeted(ctx, prompt, budget_input, budget).await;
        }
        let caller = ctx.caller();
        let now_ms = unix_ms();
        let token_count = estimate_tokens(&prompt);
        if token_count > self.max_input_tokens {
            return Err(format!(
                "Input too large: {} tokens (estimated), max allowed is {} tokens",
                token_count, self.max_input_tokens
            )
            .into());
        }

        // The structured input, when the prompt is one; parsed once above.
        let parsed_input = budget_input;
        let mut conversation = Conversation {
            user: *caller,
            messages: vec![serde_json::json!(Message {
                role: "user".into(),
                content: vec![prompt.clone().into()],
                timestamp: Some(now_ms),
                ..Default::default()
            })],
            status: ConversationStatus::Working,
            period: now_ms / 3600 / 1000,
            created_at: now_ms,
            updated_at: now_ms,
            label: Some("recall".to_string()),
            ..Default::default()
        };

        let id = self
            .conversations
            .add_conversation(ConversationRef::from(&conversation))
            .await?;
        conversation._id = id;

        let counterparty = parsed_input
            .as_ref()
            .and_then(|input| input.context.as_ref())
            .and_then(|ctx| ctx.counterparty.clone());

        let (counterparty_info, primer, notes) = tokio::join!(
            self.get_counterparty_with_timeout(counterparty),
            self.describe_primer_fresh(),
            Self::load_recall_notes(&ctx),
        );
        let notes = notes.unwrap_or_else(
            |_| json!({"notes": "unavailable", "meaning": "not evidence of absence"}),
        );

        // Gate wiki tools out of the per-pass tool schema when the Space's wiki
        // holds zero documents, preventing futile multi-turn empty wiki_search loops.
        let wiki_empty = {
            #[cfg(feature = "wiki")]
            {
                self.wiki.as_ref().is_some_and(|w| !w.has_docs())
            }
            #[cfg(not(feature = "wiki"))]
            {
                false
            }
        };
        #[cfg_attr(not(feature = "wiki"), allow(unused_mut))]
        let mut active_tools = self.tool_dependencies();
        if wiki_empty {
            #[cfg(feature = "wiki")]
            active_tools.retain(|name| name != WikiSearchTool::NAME && name != WikiReadTool::NAME);
        }

        // add bounded history conversations to provide context without bloating
        // every recall request.
        let draft_vocab = self
            .primer_cache
            .get_or_refresh_draft_vocabulary(&self.memory, &primer)
            .await;
        let primer_str = primer.to_string();
        let notes_str = serde_json::to_string(&notes).unwrap_or_default();
        let counterparty_str = serde_json::to_string(&counterparty_info).unwrap_or_default();
        let datetime_str = local_date_hour(self.clock.now_ms()).unwrap_or_default();
        let mut sections: Vec<(&str, &str)> = vec![
            ("`DESCRIBE PRIMER` Result", &primer_str),
            (
                "Space Draft Vocabulary (kip://local/draft@0.0.0)",
                &draft_vocab,
            ),
            ("Your Notes", &notes_str),
            ("Counterparty profile", &counterparty_str),
            ("Current Datetime", &datetime_str),
        ];
        if wiki_empty {
            sections.push((
                "Wiki Status",
                "0 documents stored in this Space; skip wiki lookups and query Cognitive Nexus directly.",
            ));
        }
        let chat_history = super::pass_context(
            &sections,
            super::history_context_message("history_recall", self.context_history(), now_ms),
            now_ms,
        );

        let mut runner = ctx.clone().completion_iter(
            CompletionRequest {
                instructions: super::prompts::system_prompt_str(
                    super::prompts::PromptTarget::Recall,
                    &self.prompt,
                )
                .into_owned(),
                prompt,
                chat_history,
                tools: ctx.tool_definitions(Some(&active_tools)),
                tool_choice_required: false,
                effort: self.effort,
                ..Default::default()
            },
            vec![],
        );

        let max_model_turns = self.max_model_turns();
        let started_at = now_ms;
        let mut history = RunnerHistory::for_pass(&runner);
        let mut last_output: Option<AgentOutput> = None;
        let mut total_model_turns = 0usize;
        let mut accounted_runner_turns = 0usize;
        let mut unpersisted_turns = 0usize;
        // Every failure exits through the labeled break so usage backfill and
        // the failure handling live at exactly one place below the loop.
        let failure: Option<RecallFailure> = 'run: {
            loop {
                if total_model_turns >= max_model_turns {
                    break 'run Some(RecallFailure::TurnLimit);
                }

                let Some(remaining) = recall_time_remaining(started_at) else {
                    break 'run Some(RecallFailure::Timeout);
                };

                match timeout(
                    remaining,
                    history.compact_if_needed(&mut runner, &mut conversation),
                )
                .await
                {
                    Ok(Ok(true)) => {
                        // Compaction is billed and consumes the same turn budget.
                        total_model_turns = total_model_turns.saturating_add(1);
                        accounted_runner_turns = runner.turns();
                    }
                    Ok(Ok(false)) => {}
                    Ok(Err(err)) => break 'run Some(RecallFailure::Runner(err)),
                    Err(_) => break 'run Some(RecallFailure::Timeout),
                }

                if total_model_turns >= max_model_turns {
                    break 'run Some(RecallFailure::TurnLimit);
                }

                let Some(remaining) = recall_time_remaining(started_at) else {
                    break 'run Some(RecallFailure::Timeout);
                };

                match timeout(remaining, runner.next()).await {
                    Err(_) => break 'run Some(RecallFailure::Timeout),
                    Ok(Ok(None)) => break 'run None,
                    Ok(Ok(Some(mut output))) => {
                        let runner_turns = runner.turns();
                        total_model_turns = total_model_turns
                            .saturating_add(runner_turns.saturating_sub(accounted_runner_turns));
                        accounted_runner_turns = runner_turns;

                        let is_done = runner.is_done();
                        history.append(&mut conversation, &mut output);
                        conversation.status = if output.failed_reason.is_some() {
                            ConversationStatus::Failed
                        } else if is_done {
                            ConversationStatus::Completed
                        } else {
                            ConversationStatus::Working
                        };
                        conversation.usage = output.usage.clone();
                        conversation.updated_at = unix_ms();

                        if let Some(ref failed_reason) = output.failed_reason {
                            conversation.failed_reason = Some(failed_reason.clone());
                        } else {
                            conversation.failed_reason = None;
                            push_completed_history(
                                &self.history,
                                &conversation,
                                RECALL_HISTORY_LIMIT,
                            );
                        }

                        // Persisting rewrites the full message array (O(turns^2)
                        // over a session), so intermediate Working turns are
                        // throttled; terminal statuses always persist. See
                        // PERSIST_EVERY_N_TURNS.
                        unpersisted_turns = unpersisted_turns.saturating_add(1);
                        if conversation.status != ConversationStatus::Working
                            || unpersisted_turns >= super::PERSIST_EVERY_N_TURNS
                        {
                            self.persist_conversation(&conversation).await;
                            unpersisted_turns = 0;
                        }
                        output.conversation = Some(conversation._id);
                        last_output = Some(output);

                        if conversation.status == ConversationStatus::Failed
                            || conversation.status == ConversationStatus::Completed
                        {
                            break 'run None;
                        }
                    }
                    Ok(Err(err)) => break 'run Some(RecallFailure::Runner(err)),
                }
            }
        };

        // Single failure exit. The usage snapshot happens after the error
        // occurred: failure can strike after usage was accumulated but before
        // it was copied from a runner output (e.g. right after a compaction
        // handoff), so the runner total is synced here on every failure path
        // to avoid undercounting token accounting.
        if let Some(failure) = failure {
            conversation.usage = runner.total_usage().clone();
            // A tool can finish before the following model call times out,
            // including during handoff. The last model output predates it.
            if let Some(output) = &mut last_output {
                output.tools_stats.clone_from(runner.tools_stats());
                history.add_previous_tools_stats(output);
                output.tools_usage.clone_from(runner.tools_usage());
            }
            return match failure {
                RecallFailure::TurnLimit => {
                    let reason = format!("recall exceeded model turn limit of {max_model_turns}");
                    Ok(self.failed_output(conversation, reason, last_output).await)
                }
                RecallFailure::Timeout => {
                    let reason = format!(
                        "recall timed out after {} seconds",
                        RECALL_TOTAL_TIMEOUT.as_secs()
                    );
                    Ok(self.failed_output(conversation, reason, last_output).await)
                }
                RecallFailure::Runner(err) => {
                    conversation.status = ConversationStatus::Failed;
                    conversation.failed_reason = Some(err.to_string());
                    conversation.updated_at = unix_ms();
                    self.persist_conversation(&conversation).await;
                    self.hook
                        .on_conversation_end(Self::NAME, &conversation)
                        .await;
                    Err(err)
                }
            };
        }

        // Terminal exits above always persist (any non-Working status forces
        // a write) and failure paths return early after persisting, so only a
        // Working exit — the runner returning `Ok(None)` — can still hold
        // turns skipped by the throttle.
        if unpersisted_turns > 0 && conversation.status == ConversationStatus::Working {
            self.persist_conversation(&conversation).await;
        }

        self.hook
            .on_conversation_end(Self::NAME, &conversation)
            .await;
        let output = last_output.ok_or("completion runner returned no output")?;
        #[cfg(feature = "autonomous")]
        if let Some(receipts) = &self.receipts {
            receipts
                .issue_legacy(
                    conversation._id,
                    crate::assess::split_recall_meta(&output.content).0,
                    &conversation.messages,
                )
                .await?;
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::{FUNCTION_DEFINITION, READONLY_KIP_TIMEOUT, RecallAgent};
    use crate::{
        agents::SELF_USER_ID,
        space::AppState,
        testkit::{app_state_core, create_loaded_space, models_with_configured_completer},
        types::{InputContext, RecallInput},
    };
    use anda_core::{Agent, AgentOutput, BoxError, BoxPinFut, CompletionRequest, ToolCall, Usage};
    use anda_engine::{
        context::AgentCtx,
        memory::ConversationStatus,
        model::{CompletionFeaturesDyn, Model},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };

    fn final_completer() -> crate::testkit::StaticCompleter {
        crate::testkit::StaticCompleter {
            model: "recall-final-test-model",
            content: "answer",
            history_prefix: Some("answered"),
        }
    }

    fn failed_reason_completer() -> crate::testkit::FailedReasonCompleter {
        crate::testkit::FailedReasonCompleter {
            model: "recall-failed-reason-test-model",
            reason: "recall failed",
            message: "recall failure",
        }
    }

    fn error_completer() -> crate::testkit::ErrorCompleter {
        crate::testkit::ErrorCompleter("recall-error-test-model")
    }

    #[derive(Debug)]
    struct EmptyHistoryCompleter;

    impl CompletionFeaturesDyn for EmptyHistoryCompleter {
        fn model_name(&self) -> String {
            "recall-empty-history-test-model".to_string()
        }

        fn completion(&self, _req: CompletionRequest) -> BoxPinFut<Result<AgentOutput, BoxError>> {
            Box::pin(async move {
                Ok(AgentOutput {
                    content: "no output".to_string(),
                    ..Default::default()
                })
            })
        }
    }

    #[derive(Debug)]
    struct CompactingToolLoopCompleter;

    impl CompletionFeaturesDyn for CompactingToolLoopCompleter {
        fn model_name(&self) -> String {
            "recall-compacting-tool-loop-test-model".to_string()
        }

        fn completion(&self, req: CompletionRequest) -> BoxPinFut<Result<AgentOutput, BoxError>> {
            Box::pin(async move {
                let usage = Usage {
                    input_tokens: 100_000,
                    output_tokens: 1,
                    cached_tokens: 0,
                    requests: 1,
                };

                if req.tools.is_empty() {
                    return Ok(AgentOutput {
                        content: "compacted recall handoff".to_string(),
                        usage,
                        ..Default::default()
                    });
                }

                Ok(AgentOutput {
                    tool_calls: vec![ToolCall {
                        name: "execute_kip_readonly".to_string(),
                        args: serde_json::json!({"command": "DESCRIBE PRIMER"}),
                        result: None,
                        call_id: Some("loop".to_string()),
                        remote_id: None,
                    }],
                    usage,
                    ..Default::default()
                })
            })
        }
    }

    /// First turn emits a tool call whose usage forces compaction on the next
    /// loop iteration (with `context_window = 1`), the compaction handoff
    /// succeeds, and the following model turn errors out.
    #[derive(Debug)]
    struct CompactionThenErrorCompleter {
        calls: Arc<AtomicU64>,
    }

    impl CompletionFeaturesDyn for CompactionThenErrorCompleter {
        fn model_name(&self) -> String {
            "recall-compaction-then-error-test-model".to_string()
        }

        fn completion(&self, req: CompletionRequest) -> BoxPinFut<Result<AgentOutput, BoxError>> {
            let calls = self.calls.clone();
            Box::pin(async move {
                let call = calls.fetch_add(1, Ordering::SeqCst);
                if call == 0 {
                    return Ok(AgentOutput {
                        tool_calls: vec![ToolCall {
                            name: "execute_kip_readonly".to_string(),
                            args: serde_json::json!({"command": "DESCRIBE PRIMER"}),
                            result: None,
                            call_id: Some("t0".to_string()),
                            remote_id: None,
                        }],
                        usage: Usage {
                            input_tokens: 100_000,
                            output_tokens: 1,
                            cached_tokens: 0,
                            requests: 1,
                        },
                        ..Default::default()
                    });
                }
                if req.tools.is_empty() {
                    // Compaction handoff turn: tools are cleared for the
                    // summarization request.
                    return Ok(AgentOutput {
                        content: "compacted recall handoff".to_string(),
                        usage: Usage {
                            input_tokens: 5_000,
                            output_tokens: 1,
                            cached_tokens: 0,
                            requests: 1,
                        },
                        ..Default::default()
                    });
                }
                Err("model down".into())
            })
        }
    }

    fn test_app_state_with_completer<C>(name: &str, completer: C) -> AppState
    where
        C: CompletionFeaturesDyn,
    {
        test_app_state_with_configured_completer(name, completer, |_| {})
    }

    fn test_app_state_with_configured_completer<C, F>(
        name: &str,
        completer: C,
        configure: F,
    ) -> AppState
    where
        C: CompletionFeaturesDyn,
        F: FnOnce(&mut Model),
    {
        app_state_core(
            name,
            models_with_configured_completer(completer, configure),
            vec![],
            "test",
            0,
        )
    }

    fn recall_prompt(query: &str, counterparty: Option<&str>) -> String {
        serde_json::to_string(&RecallInput {
            budget: None,
            query: query.to_string(),
            context: counterparty.map(|counterparty| InputContext {
                counterparty: Some(counterparty.to_string()),
                ..Default::default()
            }),
        })
        .unwrap()
    }

    #[test]
    fn recall_function_definition_matches_agent_contract() {
        assert_eq!(RecallAgent::NAME, "recall_memory");
        assert_eq!(FUNCTION_DEFINITION.name, RecallAgent::NAME);
        assert_eq!(FUNCTION_DEFINITION.strict, Some(true));
        // Strict decoders reject numeric bounds. RecallBudget enforces them
        // after deserialization, including for requests from non-strict models.
        let budget = &FUNCTION_DEFINITION.parameters["properties"]["budget"]["properties"];
        for (field, maximum) in [("max_tokens", 65_536), ("context_tokens", 131_072)] {
            assert_eq!(budget[field]["type"], "integer");
            assert!(budget[field].get("minimum").is_none());
            assert!(budget[field].get("maximum").is_none());
            for value in [0, maximum + 1] {
                let request: crate::recall_budget::RecallBudget =
                    serde_json::from_value(serde_json::json!({(field): value})).unwrap();
                assert!(request.validate().is_err());
            }
        }
        assert_eq!(
            FUNCTION_DEFINITION
                .parameters
                .pointer("/properties/query/type")
                .and_then(|v| v.as_str()),
            Some("string")
        );
        assert_eq!(
            FUNCTION_DEFINITION
                .parameters
                .pointer("/required")
                .and_then(|v| v.as_array())
                .map(|values| values.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>()),
            Some(vec!["query", "context", "budget"])
        );
    }

    #[test]
    fn readonly_kip_timeout_stays_bounded() {
        assert_eq!(READONLY_KIP_TIMEOUT.as_secs(), 15);
    }

    #[tokio::test]
    async fn recall_agent_trait_metadata_matches_function_definition() {
        let app = test_app_state_with_completer("recall_trait_metadata", final_completer());
        let space = create_loaded_space(&app, "recall_trait_metadata").await;

        assert_eq!(
            Agent::<AgentCtx>::name(space.recall.as_ref()),
            RecallAgent::NAME
        );
        assert_eq!(
            Agent::<AgentCtx>::description(space.recall.as_ref()),
            FUNCTION_DEFINITION.description
        );
        assert_eq!(
            Agent::<AgentCtx>::definition(space.recall.as_ref()).name,
            RecallAgent::NAME
        );
        let tools = Agent::<AgentCtx>::tool_dependencies(space.recall.as_ref());
        #[allow(unused_mut)]
        let mut expected = vec![
            "execute_kip_readonly".to_string(),
            "kip_reference".to_string(),
        ];
        #[cfg(feature = "learning")]
        expected.push("check_procedure_status".to_string());
        #[cfg(feature = "wiki")]
        expected.extend(["wiki_search".to_string(), "wiki_read".to_string()]);
        assert_eq!(tools, expected);
    }

    #[tokio::test]
    async fn recall_run_uses_history_and_tolerates_missing_counterparty_profile() {
        let app = test_app_state_with_completer("recall_history", final_completer());
        let space = create_loaded_space(&app, "recall_history").await;
        let ctx = space.ctx_for_test(SELF_USER_ID, RecallAgent::NAME).unwrap();

        let first = Agent::<AgentCtx>::run(
            space.recall.as_ref(),
            ctx.clone(),
            recall_prompt("what is remembered?", None),
            vec![],
        )
        .await
        .unwrap();
        assert_eq!(first.conversation, Some(1));

        let second = Agent::<AgentCtx>::run(
            space.recall.as_ref(),
            ctx,
            recall_prompt("what about this missing person?", Some("missing-person")),
            vec![],
        )
        .await
        .unwrap();
        assert_eq!(second.conversation, Some(2));

        let stored = space
            .get_conversation(Some("recall".to_string()), 2)
            .await
            .unwrap();
        assert_eq!(stored.status, ConversationStatus::Completed);
    }

    #[tokio::test]
    async fn recall_run_persists_model_failed_reason_and_model_errors() {
        let app = test_app_state_with_completer("recall_failed_reason", failed_reason_completer());
        let space = create_loaded_space(&app, "recall_failed_reason").await;
        let ctx = space.ctx_for_test(SELF_USER_ID, RecallAgent::NAME).unwrap();
        let output = Agent::<AgentCtx>::run(
            space.recall.as_ref(),
            ctx,
            recall_prompt("fail this recall", None),
            vec![],
        )
        .await
        .unwrap();
        let conversation_id = output.conversation.unwrap();
        let stored = space
            .get_conversation(Some("recall".to_string()), conversation_id)
            .await
            .unwrap();
        assert_eq!(stored.status, ConversationStatus::Failed);
        assert_eq!(stored.failed_reason.as_deref(), Some("recall failed"));

        let app = test_app_state_with_completer("recall_model_error", error_completer());
        let space = create_loaded_space(&app, "recall_model_error").await;
        let ctx = space.ctx_for_test(SELF_USER_ID, RecallAgent::NAME).unwrap();
        let err = Agent::<AgentCtx>::run(
            space.recall.as_ref(),
            ctx,
            recall_prompt("error this recall", None),
            vec![],
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("model error"));

        let stored = space
            .get_conversation(Some("recall".to_string()), 1)
            .await
            .unwrap();
        assert_eq!(stored.status, ConversationStatus::Failed);
        assert!(
            stored
                .failed_reason
                .as_deref()
                .unwrap()
                .contains("model error")
        );
    }

    #[tokio::test]
    async fn recall_run_preserves_input_when_chat_history_is_empty() {
        let app = test_app_state_with_completer("recall_empty_history", EmptyHistoryCompleter);
        let space = create_loaded_space(&app, "recall_empty_history").await;
        let ctx = space.ctx_for_test(SELF_USER_ID, RecallAgent::NAME).unwrap();

        let output = Agent::<AgentCtx>::run(
            space.recall.as_ref(),
            ctx,
            recall_prompt("anything stored?", None),
            vec![],
        )
        .await
        .unwrap();

        let stored = space
            .get_conversation(Some("recall".to_string()), output.conversation.unwrap())
            .await
            .unwrap();
        assert_eq!(stored.status, ConversationStatus::Completed);
        // The anomalous empty model output must not erase the original input.
        assert_eq!(stored.messages.len(), 1);
    }

    #[tokio::test]
    async fn recall_run_rejects_oversized_input_before_persisting() {
        let app = test_app_state_with_completer("recall_input_too_large", final_completer());
        let space = create_loaded_space(&app, "recall_input_too_large").await;
        let ctx = space.ctx_for_test(SELF_USER_ID, RecallAgent::NAME).unwrap();
        let prompt = "x ".repeat(1_000_000);

        let err = Agent::<AgentCtx>::run(space.recall.as_ref(), ctx, prompt, vec![])
            .await
            .unwrap_err();

        assert!(err.to_string().contains("Input too large"));
        assert_eq!(space.recall.conversations_collection.len(), 0);
    }

    #[tokio::test]
    async fn recall_failure_after_compaction_backfills_runner_usage() {
        let app = test_app_state_with_configured_completer(
            "recall_usage_backfill",
            CompactionThenErrorCompleter {
                calls: Arc::new(AtomicU64::new(0)),
            },
            |model| {
                model.context_window = 1;
            },
        );
        let space = create_loaded_space(&app, "recall_usage_backfill").await;
        let ctx = space.ctx_for_test(SELF_USER_ID, RecallAgent::NAME).unwrap();

        let err = Agent::<AgentCtx>::run(
            space.recall.as_ref(),
            ctx,
            recall_prompt("fail after compaction", None),
            vec![],
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("model down"));

        let stored = space
            .get_conversation(Some("recall".to_string()), 1)
            .await
            .unwrap();
        assert_eq!(stored.status, ConversationStatus::Failed);
        // The failing turn came right after a successful compaction handoff.
        // Without backfilling from runner.total_usage() the stored usage would
        // miss the 5_000-token handoff turn and record only 100_000.
        assert_eq!(stored.usage.input_tokens, 105_000);
    }

    #[tokio::test]
    async fn recall_run_enforces_total_model_turn_limit_across_compaction() {
        let app = test_app_state_with_configured_completer(
            "recall_total_turn_limit",
            CompactingToolLoopCompleter,
            |model| {
                model.context_window = 1;
            },
        );
        let space = create_loaded_space(&app, "recall_total_turn_limit").await;
        let ctx = space.ctx_for_test(SELF_USER_ID, RecallAgent::NAME).unwrap();

        let output = Agent::<AgentCtx>::run(
            space.recall.as_ref(),
            ctx,
            recall_prompt("loop until the guardrail stops it", None),
            vec![],
        )
        .await
        .unwrap();

        let failed_reason = output.failed_reason.as_deref().unwrap_or_default();
        assert!(failed_reason.contains("recall exceeded model turn limit of 7"));
        // Turns 1, 3 and 5 called the tool; a compaction followed each.
        assert_eq!(output.tools_stats["execute_kip_readonly"].calls, 3);

        let stored = space
            .get_conversation(Some("recall".to_string()), output.conversation.unwrap())
            .await
            .unwrap();
        assert_eq!(stored.status, ConversationStatus::Failed);
        assert_eq!(
            stored.failed_reason.as_deref(),
            Some("recall exceeded model turn limit of 7")
        );
    }

    /// `recall_max_rounds` was a declared policy knob nothing read: its
    /// default equals the compiled fallback, so raising it changed nothing
    /// and the gap was invisible. Same space, same looping model, one
    /// `update_space` apart.
    #[tokio::test]
    async fn recall_turn_limit_follows_the_space_policy() {
        use crate::types::{MemoryPolicy, UpdateSpaceInput};

        let app = test_app_state_with_configured_completer(
            "recall_policy_turn_limit",
            CompactingToolLoopCompleter,
            |model| {
                model.context_window = 1;
            },
        );
        let space = create_loaded_space(&app, "recall_policy_turn_limit").await;

        space
            .update(UpdateSpaceInput {
                memory_policy: Some(MemoryPolicy {
                    recall_max_rounds: 3,
                    ..Default::default()
                }),
                ..Default::default()
            })
            .await
            .unwrap();

        let ctx = space.ctx_for_test(SELF_USER_ID, RecallAgent::NAME).unwrap();
        let output = Agent::<AgentCtx>::run(
            space.recall.as_ref(),
            ctx,
            recall_prompt("loop until the guardrail stops it", None),
            vec![],
        )
        .await
        .unwrap();

        let failed_reason = output.failed_reason.as_deref().unwrap_or_default();
        assert!(
            failed_reason.contains("recall exceeded model turn limit of 3"),
            "{failed_reason}"
        );
    }

    #[derive(Debug)]
    struct PausedToolLoop {
        calls: Arc<AtomicU64>,
        waiting: Arc<tokio::sync::Notify>,
        resume: Arc<tokio::sync::Notify>,
    }

    impl CompletionFeaturesDyn for PausedToolLoop {
        fn model_name(&self) -> String {
            "product-recall-failure".into()
        }

        fn completion(&self, _: CompletionRequest) -> BoxPinFut<Result<AgentOutput, BoxError>> {
            let calls = self.calls.clone();
            let waiting = self.waiting.clone();
            let resume = self.resume.clone();
            Box::pin(async move {
                if calls.fetch_add(1, Ordering::SeqCst) > 0 {
                    waiting.notify_one();
                    resume.notified().await;
                }
                Ok(AgentOutput {
                    content: "stale partial memory".into(),
                    tool_calls: vec![ToolCall {
                        name: "kip_reference".into(),
                        args: serde_json::json!({"document":"index"}),
                        call_id: Some("reference".into()),
                        ..Default::default()
                    }],
                    ..Default::default()
                })
            })
        }
    }

    #[tokio::test]
    async fn recall_timeout_counts_the_tool_before_the_stalled_model_call() {
        let app = test_app_state_with_completer(
            "recall_timeout_stats",
            PausedToolLoop {
                calls: Arc::new(AtomicU64::new(0)),
                waiting: Default::default(),
                resume: Default::default(),
            },
        );
        let space = create_loaded_space(&app, "recall_timeout_stats").await;
        tokio::time::pause();
        let output = space
            .query(
                SELF_USER_ID,
                crate::payload::StringOr::String("Read past memory".into()),
            )
            .await
            .unwrap();
        assert!(output.failed_reason.unwrap().contains("timed out"));
        assert_eq!(output.tools_stats["kip_reference"].calls, 1);
        space.close().await.unwrap();
    }

    #[tokio::test]
    async fn product_changes_fence_recall_timeout_and_turn_limit_outputs() {
        for timed_out in [false, true] {
            let waiting = Arc::new(tokio::sync::Notify::new());
            let resume = Arc::new(tokio::sync::Notify::new());
            let app = test_app_state_with_completer(
                "product_recall_failure",
                PausedToolLoop {
                    calls: Arc::new(AtomicU64::new(0)),
                    waiting: waiting.clone(),
                    resume: resume.clone(),
                },
            );
            let space = create_loaded_space(&app, "product_recall_failure").await;
            space
                .update(crate::types::UpdateSpaceInput {
                    memory_policy: Some(crate::types::MemoryPolicy {
                        recall_max_rounds: 2,
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .await
                .unwrap();
            if timed_out {
                tokio::time::pause();
            }
            let running = space.clone();
            let task = tokio::spawn(async move {
                running
                    .query(
                        SELF_USER_ID,
                        crate::payload::StringOr::String("Read past memory".into()),
                    )
                    .await
            });
            waiting.notified().await;
            let mut state = space.product_control.snapshot();
            state.epoch += 1;
            space.product_control.save(state).await.unwrap();
            if timed_out {
                tokio::time::advance(
                    super::RECALL_TOTAL_TIMEOUT + std::time::Duration::from_secs(1),
                )
                .await;
            } else {
                resume.notify_one();
            }
            let error = task.await.unwrap().unwrap_err();
            assert!(error.to_string().contains("memory changed"), "{error}");
            let conversation = space
                .get_conversation(Some("recall".into()), 1)
                .await
                .unwrap();
            let reason = conversation.failed_reason.unwrap();
            assert!(
                reason.contains(if timed_out { "timed out" } else { "turn limit" }),
                "{reason}"
            );
            if timed_out {
                tokio::time::resume();
            }
            space.close().await.unwrap();
        }
    }

    #[cfg(feature = "wiki")]
    #[tokio::test]
    async fn empty_wiki_gates_wiki_tools_until_a_document_is_committed() {
        let seen_tools: Arc<std::sync::Mutex<Vec<Vec<String>>>> = Default::default();
        #[derive(Debug)]
        struct ToolCaptureCompleter(Arc<std::sync::Mutex<Vec<Vec<String>>>>);
        impl CompletionFeaturesDyn for ToolCaptureCompleter {
            fn model_name(&self) -> String {
                "recall-empty-wiki-gate-test-model".to_string()
            }

            fn completion(
                &self,
                req: CompletionRequest,
            ) -> BoxPinFut<Result<AgentOutput, BoxError>> {
                let names = req.tools.iter().map(|t| t.name.clone()).collect();
                self.0.lock().unwrap().push(names);
                Box::pin(async {
                    Ok(AgentOutput {
                        content: "done".into(),
                        ..Default::default()
                    })
                })
            }
        }

        let app = test_app_state_with_completer(
            "recall_empty_wiki_gate",
            ToolCaptureCompleter(seen_tools.clone()),
        );
        let space = create_loaded_space(&app, "recall_empty_wiki_gate").await;
        let ctx = space.ctx_for_test(SELF_USER_ID, RecallAgent::NAME).unwrap();

        Agent::<AgentCtx>::run(
            space.recall.as_ref(),
            ctx.clone(),
            recall_prompt("check empty wiki", None),
            vec![],
        )
        .await
        .unwrap();

        space
            .wiki
            .commit(
                "tester".to_string(),
                crate::wiki::WikiCommitInput {
                    title: "Policy".to_string(),
                    content: "# Policy\n\nRotate keys monthly.\n".to_string(),
                    ..Default::default()
                },
                anda_engine::unix_ms(),
            )
            .await
            .unwrap();

        Agent::<AgentCtx>::run(
            space.recall.as_ref(),
            ctx,
            recall_prompt("check populated wiki", None),
            vec![],
        )
        .await
        .unwrap();

        let captured = seen_tools.lock().unwrap().clone();
        assert_eq!(captured.len(), 2);
        assert!(
            !captured[0]
                .iter()
                .any(|t| t == "wiki_search" || t == "wiki_read"),
            "empty wiki should gate wiki tools: {:?}",
            captured[0]
        );
        assert!(
            captured[1].iter().any(|t| t == "wiki_search")
                && captured[1].iter().any(|t| t == "wiki_read"),
            "populated wiki should expose wiki tools: {:?}",
            captured[1]
        );
        space.close().await.unwrap();
    }
}
