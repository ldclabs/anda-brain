//! Local KIP 2.0 memory-tool bridge bound directly to `anda_kip` 0.17 and
//! `anda_cognitive_nexus` 0.18 while sharing `anda_engine`'s `Conversations`
//! and `Resource` AndaDB storage types.
use anda_cognitive_nexus::CognitiveNexus;
use anda_core::{
    BoxError, FunctionDefinition, Json, Principal, Resource, ResourceRef, StateFeatures, Tool,
    ToolEffect, ToolGroupInfo, ToolOutput, ToolPresentation, Usage,
};
use anda_db::{
    collection::{Collection, CollectionConfig},
    database::AndaDB,
    error::DBError,
    schema::Fv,
};
use anda_db_tfs::jieba_tokenizer;
use anda_engine::{
    context::BaseCtx,
    extension::shell::preview_output,
    memory::{
        Conversation, ConversationRef, ConversationStatus, Conversations, memory_tool_group_info,
    },
    unix_ms,
};
use anda_kip::{
    ErrorObject, Execution, KIP_FUNCTION_DEFINITION, KIP_READONLY_FUNCTION_DEFINITION, KipError,
    KipErrorCode, Operation, OperationResult, ReadBinding, Request, RequestOptions, Response,
    TopLevelStatus, execute_request, execute_request_readonly,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, json};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

const MAX_KIP_MODEL_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_MEMORY_MODEL_OUTPUT_BYTES: usize = 32 * 1024;

/// Default KIP tool function definition used by [`MemoryManagement`].
pub static FUNCTION_DEFINITION: LazyLock<FunctionDefinition> =
    LazyLock::new(|| serde_json::from_value(KIP_FUNCTION_DEFINITION.clone()).unwrap());

/// Default read-only KIP tool function definition used by [`MemoryReadonly`].
pub static READONLY_FUNCTION_DEFINITION: LazyLock<FunctionDefinition> =
    LazyLock::new(|| serde_json::from_value(KIP_READONLY_FUNCTION_DEFINITION.clone()).unwrap());

/// One entry of [`KipArgs::operations`].
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum KipOperation {
    /// Just the command text.
    Command(String),
    /// The full operation, with its own `op_id` and parameters.
    Operation(Box<Operation>),
}

impl From<KipOperation> for Operation {
    fn from(op: KipOperation) -> Self {
        match op {
            KipOperation::Command(command) => Operation::new(command),
            KipOperation::Operation(operation) => *operation,
        }
    }
}

/// The model-facing arguments of `execute_kip` and `execute_kip_readonly`.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct KipArgs {
    /// A single complete KIP command. Mutually exclusive with `operations`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,

    /// Several KIP commands in one round-trip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operations: Option<Vec<KipOperation>>,

    /// How the operations relate to one another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<Execution>,

    /// The read coordinate to bind every operation to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<ReadBinding>,

    /// Values bound into the commands' `:placeholders`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameters: Option<Map<String, Json>>,

    /// Validate and plan without committing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dry_run: Option<bool>,
}

impl KipArgs {
    /// Builds the read-only tool envelope.
    #[allow(clippy::result_large_err)]
    pub fn into_readonly_request(self) -> Result<Request, KipError> {
        let mut request = self.into_request()?;
        if request.operations.len() > 1 && request.execution.is_none() {
            request.execution = Some(Execution::new(anda_kip::ExecutionMode::Independent));
        }
        Ok(request)
    }

    /// Builds the wire envelope these arguments describe.
    #[allow(clippy::result_large_err)]
    pub fn into_request(self) -> Result<Request, KipError> {
        let operations = match (self.command, self.operations) {
            (Some(command), None) => vec![Operation::new(command)],
            (None, Some(operations)) => operations.into_iter().map(Operation::from).collect(),
            (Some(_), Some(_)) => {
                return Err(KipError::invalid_request_envelope(
                    "send either a single `command` or an `operations` batch, never both",
                ));
            }
            (None, None) => {
                return Err(KipError::invalid_request_envelope(
                    "send a `command` or an `operations` batch",
                ));
            }
        };

        Ok(Request {
            operations,
            execution: self.execution,
            read: self.read,
            parameters: self.parameters,
            options: self.dry_run.map(|dry_run| RequestOptions {
                dry_run: Some(dry_run),
                ..Default::default()
            }),
            ..Default::default()
        })
    }
}

fn kip_page(result: Json, next_cursor: Option<String>) -> Response {
    Response {
        results: vec![OperationResult::ok(result)],
        next_cursor,
        ..Default::default()
    }
}

fn kip_error_from_object(error: ErrorObject) -> KipError {
    let code = KipErrorCode::from_name(&error.code).unwrap_or(KipErrorCode::InternalError);
    let mut err = KipError::new(code, error.message);
    if let Some(hint) = error.hint {
        err = err.with_hint(hint);
    }
    if let Some(details) = error.details {
        err = err.with_details(details);
    }
    err
}

#[allow(clippy::result_large_err)]
fn kip_result(response: Response) -> Result<Json, KipError> {
    let error = response
        .error
        .or_else(|| response.results.first().and_then(|r| r.error.clone()));
    match error {
        Some(error) => Err(kip_error_from_object(error)),
        None => Ok(response
            .results
            .into_iter()
            .next()
            .and_then(|r| r.result)
            .unwrap_or(Json::Null)),
    }
}

fn kip_output(res: Response) -> ToolOutput<Response> {
    let model_output = serde_json::to_string(&res).ok().and_then(|serialized| {
        if serialized.len() > MAX_KIP_MODEL_OUTPUT_BYTES {
            const HINT: &str =
                "\n[KIP response truncated; narrow your query with LIMIT or specific fields]";
            let mut text =
                preview_output(&serialized, MAX_KIP_MODEL_OUTPUT_BYTES - HINT.len()).text;
            text.push_str(HINT);
            Some(ToolPresentation {
                text,
                media: Vec::new(),
            })
        } else {
            None
        }
    });
    ToolOutput {
        model_output,
        is_error: if res.status == TopLevelStatus::Succeeded {
            None
        } else {
            Some(true)
        },
        output: res,
        artifacts: Vec::new(),
        usage: Usage::default(),
        tools_usage: HashMap::new(),
    }
}

/// High-level memory manager for conversations, resources, and the Cognitive Nexus.
#[derive(Debug, Clone)]
pub struct MemoryManagement {
    nexus: Arc<CognitiveNexus>,
    conversations: Conversations,
    conversations_col: Arc<Collection>,
    resources: Arc<Collection>,
    kip_function_definitions: FunctionDefinition,
}

#[allow(clippy::result_large_err)]
impl MemoryManagement {
    /// Opens or creates all memory collections and connects them to a nexus.
    pub async fn connect(db: Arc<AndaDB>, nexus: Arc<CognitiveNexus>) -> Result<Self, BoxError> {
        let conversations = Conversations::connect(db.clone(), "conversations".to_string()).await?;
        let mut conv_schema = Conversation::schema()?;
        conv_schema.with_version(4);
        let conversations_col = db
            .open_or_create_collection(
                conv_schema,
                CollectionConfig {
                    name: "conversations".to_string(),
                    description: "conversations collection".to_string(),
                },
                async |_| Ok::<(), DBError>(()),
            )
            .await?;

        let schema = Resource::schema()?;
        let resources = db
            .open_or_create_collection(
                schema,
                CollectionConfig {
                    name: "resources".to_string(),
                    description: "Resources collection".to_string(),
                },
                async |collection| {
                    collection.set_tokenizer(jieba_tokenizer());
                    collection.create_btree_index_nx(&["tags"]).await?;
                    collection.create_btree_index_nx(&["hash"]).await?;
                    collection.create_btree_index_nx(&["mime_type"]).await?;
                    collection
                        .create_bm25_index_nx(&["name", "description", "metadata"])
                        .await?;
                    Ok::<(), DBError>(())
                },
            )
            .await?;

        Ok(Self {
            nexus,
            conversations,
            conversations_col,
            resources,
            kip_function_definitions: FUNCTION_DEFINITION.clone(),
        })
    }

    /// Returns the shared Cognitive Nexus handle.
    pub fn nexus(&self) -> Arc<CognitiveNexus> {
        self.nexus.clone()
    }

    /// Returns the largest conversation document ID currently known.
    pub fn max_conversation_id(&self) -> u64 {
        self.conversations_col.max_document_id()
    }

    /// Runs one read-only KIP command as the engine itself.
    pub async fn query(
        &self,
        command: &str,
        parameters: Option<Map<String, Json>>,
    ) -> Result<Json, KipError> {
        let request = Request {
            parameters,
            ..Request::single(command)
        };
        kip_result(execute_request_readonly(&self.nexus.system_session(), &request).await)
    }

    /// Runs one state-changing KIP command as the engine itself.
    pub async fn execute(
        &self,
        command: &str,
        parameters: Option<Map<String, Json>>,
    ) -> Result<Json, KipError> {
        let request = Request {
            parameters,
            ..Request::single(command)
        };
        kip_result(execute_request(&self.nexus.system_session(), &request).await)
    }

    /// Describes the Cognitive Nexus primer.
    pub async fn describe_primer(&self) -> Result<Json, KipError> {
        self.query("DESCRIBE PRIMER", None).await
    }

    /// Retrieves a resource by ID.
    pub async fn get_resource(&self, id: u64) -> Result<Resource, DBError> {
        self.resources.get_as(id).await
    }

    /// Retrieves a resource on behalf of `caller`, enforcing ownership.
    pub async fn get_resource_for(
        &self,
        caller: &Principal,
        conversation: u64,
        id: u64,
    ) -> Result<Resource, BoxError> {
        let conversation = self.get_conversation(conversation).await?;
        if &conversation.user != caller {
            return Err("permission denied".into());
        }
        if !conversation
            .resources
            .iter()
            .chain(conversation.artifacts.iter())
            .any(|resource| resource._id == id)
        {
            return Err(format!(
                "permission denied: resource {id} does not belong to conversation {}",
                conversation._id
            )
            .into());
        }
        Ok(self.get_resource(id).await?)
    }

    /// Adds a resource and returns its ID.
    #[allow(dead_code)]
    pub async fn add_resource(&self, resource: ResourceRef<'_>) -> Result<u64, DBError> {
        self.resources.add_from(&resource).await
    }

    /// Adds a conversation and returns its ID.
    pub async fn add_conversation(
        &self,
        conversation: ConversationRef<'_>,
    ) -> Result<u64, DBError> {
        self.conversations.add_conversation(conversation).await
    }

    /// Updates selected conversation fields.
    pub async fn update_conversation(
        &self,
        id: u64,
        fields: BTreeMap<String, Fv>,
    ) -> Result<(), DBError> {
        self.conversations.update_conversation(id, fields).await
    }

    /// Retrieves a conversation by ID.
    pub async fn get_conversation(&self, id: u64) -> Result<Conversation, DBError> {
        self.conversations.get_conversation(id).await
    }

    /// Deletes a conversation by ID.
    pub async fn delete_conversation(&self, id: u64) -> Result<bool, DBError> {
        self.conversations.delete_conversation(id).await
    }

    /// Lists a user's conversations with cursor-based pagination.
    pub async fn list_conversations_by_user(
        &self,
        user: &Principal,
        cursor: Option<String>,
        limit: Option<usize>,
    ) -> Result<(Vec<Conversation>, Option<String>), BoxError> {
        self.conversations
            .list_conversations_by_user(user, cursor, limit)
            .await
    }

    /// Searches a user's conversations by text query.
    pub async fn search_conversations(
        &self,
        user: &Principal,
        query: String,
        limit: Option<usize>,
    ) -> Result<Vec<Conversation>, BoxError> {
        self.conversations
            .search_conversations(user, query, limit)
            .await
    }
}

impl Tool<BaseCtx> for MemoryManagement {
    type Args = KipArgs;
    type Output = Response;

    fn name(&self) -> String {
        self.kip_function_definitions.name.clone()
    }

    fn description(&self) -> String {
        self.kip_function_definitions.description.clone()
    }

    fn group(&self) -> Option<ToolGroupInfo> {
        Some(memory_tool_group_info())
    }

    fn definition(&self) -> FunctionDefinition {
        self.kip_function_definitions.clone()
    }

    fn effect(&self, _args: &Json) -> ToolEffect {
        ToolEffect::Mutating
    }

    async fn call(
        &self,
        _ctx: BaseCtx,
        request: Self::Args,
        _resources: Vec<Resource>,
    ) -> Result<ToolOutput<Self::Output>, BoxError> {
        let res = match request.into_request() {
            Ok(request) => execute_request(&self.nexus.system_session(), &request).await,
            Err(err) => Response::from(err),
        };
        Ok(kip_output(res))
    }
}

/// Read-only KIP tool for memory management.
#[derive(Debug, Clone)]
pub struct MemoryReadonly {
    memory: Arc<MemoryManagement>,
    kip_function_definitions: FunctionDefinition,
}

impl MemoryReadonly {
    /// Function name used when registering the read-only KIP tool.
    pub const NAME: &'static str = "execute_kip_readonly";

    /// Creates a new MemoryReadonly instance.
    #[cfg(test)]
    #[allow(dead_code)]
    pub fn new(memory: Arc<MemoryManagement>) -> Self {
        Self {
            memory,
            kip_function_definitions: READONLY_FUNCTION_DEFINITION.clone(),
        }
    }
}

impl Tool<BaseCtx> for MemoryReadonly {
    type Args = KipArgs;
    type Output = Response;

    fn name(&self) -> String {
        self.kip_function_definitions.name.clone()
    }

    fn description(&self) -> String {
        self.kip_function_definitions.description.clone()
    }

    fn group(&self) -> Option<ToolGroupInfo> {
        Some(memory_tool_group_info())
    }

    fn definition(&self) -> FunctionDefinition {
        self.kip_function_definitions.clone()
    }

    fn effect(&self, _args: &Json) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    async fn call(
        &self,
        _ctx: BaseCtx,
        request: Self::Args,
        _resources: Vec<Resource>,
    ) -> Result<ToolOutput<Self::Output>, BoxError> {
        let res = match request.into_readonly_request() {
            Ok(request) => {
                execute_request_readonly(&self.memory.nexus.system_session(), &request).await
            }
            Err(err) => Response::from(err),
        };
        Ok(kip_output(res))
    }
}

/// Arguments for "memory_api" tool.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum MemoryToolArgs {
    GetResource {
        _id: u64,
        conversation: u64,
    },
    GetConversation {
        _id: u64,
    },
    GetConversationDelta {
        _id: u64,
        messages_offset: usize,
        artifacts_offset: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    StopConversation {
        _id: u64,
    },
    SteerConversation {
        _id: u64,
        message: String,
    },
    FollowUpConversation {
        _id: u64,
        message: String,
    },
    DeleteConversation {
        _id: u64,
    },
    ListPrevConversations {
        cursor: Option<String>,
        limit: Option<usize>,
    },
    SearchConversations {
        query: String,
        limit: Option<usize>,
    },
}

/// Unified conversation/resource API tool.
#[derive(Debug, Clone)]
pub struct MemoryTool {
    memory: Arc<MemoryManagement>,
}

impl MemoryTool {
    pub const NAME: &'static str = "memory_api";

    pub fn new(memory: Arc<MemoryManagement>) -> Self {
        Self { memory }
    }

    async fn run(
        &self,
        ctx: &BaseCtx,
        args: MemoryToolArgs,
    ) -> Result<ToolOutput<Response>, BoxError> {
        match args {
            MemoryToolArgs::GetResource { _id, conversation } => {
                let res = self
                    .memory
                    .get_resource_for(ctx.caller(), conversation, _id)
                    .await?;
                let mut out = ToolOutput::new(kip_page(json!(res), None));
                let text = serde_json::to_string(&res).unwrap_or_default();
                if text.len() > MAX_MEMORY_MODEL_OUTPUT_BYTES {
                    out.model_output = Some(ToolPresentation {
                        text: preview_output(&text, MAX_MEMORY_MODEL_OUTPUT_BYTES).text,
                        media: Vec::new(),
                    });
                }
                Ok(out)
            }
            MemoryToolArgs::GetConversation { _id } => {
                let conversation = self.memory.get_conversation(_id).await?;
                if &conversation.user != ctx.caller() {
                    return Err("permission denied".into());
                }
                Ok(ToolOutput::new(kip_page(json!(conversation), None)))
            }
            MemoryToolArgs::GetConversationDelta {
                _id,
                messages_offset,
                artifacts_offset,
                limit,
            } => {
                let conversation = self.memory.get_conversation(_id).await?;
                if &conversation.user != ctx.caller() {
                    return Err("permission denied".into());
                }
                let total = conversation.messages.len();
                let mut delta = conversation.into_delta(messages_offset, artifacts_offset);
                let offset = messages_offset.min(total);
                delta.messages.truncate(limit.unwrap_or(usize::MAX).max(1));
                let end = offset + delta.messages.len();
                let mut payload = json!(delta);
                if end < total {
                    payload["next_messages_offset"] = json!(end);
                }
                Ok(ToolOutput::new(kip_page(payload, None)))
            }
            MemoryToolArgs::StopConversation { _id } => {
                let mut conversation = self.memory.get_conversation(_id).await?;
                if &conversation.user != ctx.caller() {
                    return Err("permission denied".into());
                }
                if conversation.status == ConversationStatus::Working
                    || conversation.status == ConversationStatus::Submitted
                {
                    conversation.status = ConversationStatus::Cancelled;
                    conversation.updated_at = unix_ms();
                    let changes = BTreeMap::from([
                        (
                            "status".to_string(),
                            Fv::Text(conversation.status.to_string()),
                        ),
                        ("updated_at".to_string(), Fv::U64(conversation.updated_at)),
                    ]);
                    self.memory.update_conversation(_id, changes).await?;
                }
                Ok(ToolOutput::new(kip_page(json!(conversation), None)))
            }
            MemoryToolArgs::SteerConversation { _id, message } => {
                if message.trim().is_empty() {
                    return Err("steering message cannot be empty".into());
                }
                let mut conversation = self.memory.get_conversation(_id).await?;
                if &conversation.user != ctx.caller() {
                    return Err("permission denied".into());
                }
                let mut msgs = conversation.steering_messages.clone().unwrap_or_default();
                msgs.push(message);
                conversation.steering_messages = Some(msgs.clone());
                conversation.updated_at = unix_ms();
                let changes = BTreeMap::from([
                    ("steering_messages".to_string(), msgs.into()),
                    ("updated_at".to_string(), Fv::U64(conversation.updated_at)),
                ]);
                self.memory.update_conversation(_id, changes).await?;
                Ok(ToolOutput::new(kip_page(json!(conversation), None)))
            }
            MemoryToolArgs::FollowUpConversation { _id, message } => {
                if message.trim().is_empty() {
                    return Err("follow-up message cannot be empty".into());
                }
                let mut conversation = self.memory.get_conversation(_id).await?;
                if &conversation.user != ctx.caller() {
                    return Err("permission denied".into());
                }
                let mut msgs = conversation.follow_up_messages.clone().unwrap_or_default();
                msgs.push(message);
                conversation.follow_up_messages = Some(msgs.clone());
                conversation.updated_at = unix_ms();
                let changes = BTreeMap::from([
                    ("follow_up_messages".to_string(), msgs.into()),
                    ("updated_at".to_string(), Fv::U64(conversation.updated_at)),
                ]);
                self.memory.update_conversation(_id, changes).await?;
                Ok(ToolOutput::new(kip_page(json!(conversation), None)))
            }
            MemoryToolArgs::DeleteConversation { _id } => {
                let conversation = self.memory.get_conversation(_id).await?;
                if &conversation.user != ctx.caller() {
                    return Err("permission denied".into());
                }
                let deleted = self.memory.delete_conversation(_id).await?;
                Ok(ToolOutput::new(kip_page(
                    json!({ "deleted": deleted }),
                    None,
                )))
            }
            MemoryToolArgs::ListPrevConversations { cursor, limit } => {
                let cursor = cursor.filter(|cursor| !cursor.is_empty());
                let (conversations, next_cursor) = self
                    .memory
                    .list_conversations_by_user(ctx.caller(), cursor, limit)
                    .await?;
                Ok(ToolOutput::new(kip_page(json!(conversations), next_cursor)))
            }
            MemoryToolArgs::SearchConversations { query, limit } => {
                let conversations = self
                    .memory
                    .search_conversations(ctx.caller(), query, limit)
                    .await?;
                Ok(ToolOutput::new(kip_page(json!(conversations), None)))
            }
        }
    }
}

fn memory_tool_schema() -> Json {
    json!({
        "type": "object",
        "description": "Select one memory API action with type, then provide the fields used by that action. Fields not used by the selected type should be null.",
        "properties": {
            "type": {
                "type": "string",
                "enum": [
                    "GetResource",
                    "GetConversation",
                    "GetConversationDelta",
                    "StopConversation",
                    "SteerConversation",
                    "FollowUpConversation",
                    "DeleteConversation",
                    "ListPrevConversations",
                    "SearchConversations"
                ],
                "description": "Memory API action to perform."
            },
            "_id": {
                "type": ["integer", "null"],
                "description": "Resource or conversation ID. Required for actions that target a single resource or conversation."
            },
            "conversation": {
                "type": ["integer", "null"],
                "description": "Conversation ID containing the resource. Required for GetResource."
            },
            "messages_offset": {
                "type": ["integer", "null"],
                "description": "Messages offset for GetConversationDelta. Use 0 for the first delta read."
            },
            "artifacts_offset": {
                "type": ["integer", "null"],
                "description": "Artifacts offset for GetConversationDelta. Use 0 for the first delta read."
            },
            "message": {
                "type": ["string", "null"],
                "description": "Message used by SteerConversation or FollowUpConversation."
            },
            "cursor": {
                "type": ["string", "null"],
                "description": "Pagination cursor for ListPrevConversations. Use null for the first page."
            },
            "limit": {
                "type": ["integer", "null"],
                "description": "Maximum results for listing or searching conversations, or maximum messages for GetConversationDelta. Use null for the default."
            },
            "query": {
                "type": ["string", "null"],
                "description": "Search query for SearchConversations."
            }
        },
        "required": [
            "type",
            "_id",
            "conversation",
            "messages_offset",
            "artifacts_offset",
            "message",
            "cursor",
            "limit",
            "query"
        ],
        "additionalProperties": false
    })
}

impl Tool<BaseCtx> for MemoryTool {
    type Args = MemoryToolArgs;
    type Output = Response;

    fn name(&self) -> String {
        Self::NAME.to_string()
    }

    fn description(&self) -> String {
        "A unified API for managing conversations and memory. Supports retrieving resources and conversation details, stopping or steering in-progress conversations, sending follow-up messages, deleting conversations, listing previous conversations with pagination, and searching conversation history by keyword.".to_string()
    }

    fn group(&self) -> Option<ToolGroupInfo> {
        Some(memory_tool_group_info())
    }

    fn definition(&self) -> FunctionDefinition {
        FunctionDefinition {
            name: self.name(),
            description: self.description(),
            parameters: memory_tool_schema(),
            strict: Some(true),
        }
    }

    fn effect(&self, args: &Json) -> ToolEffect {
        match args["type"].as_str() {
            Some(
                "GetResource"
                | "GetConversation"
                | "GetConversationDelta"
                | "ListPrevConversations"
                | "SearchConversations",
            ) => ToolEffect::ReadOnly,
            _ => ToolEffect::Mutating,
        }
    }

    async fn call(
        &self,
        ctx: BaseCtx,
        args: Self::Args,
        _resources: Vec<Resource>,
    ) -> Result<ToolOutput<Self::Output>, BoxError> {
        self.run(&ctx, args).await
    }
}
