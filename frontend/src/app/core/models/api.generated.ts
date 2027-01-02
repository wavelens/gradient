// Generated from docs/gradient-api.yaml by gradient-api-spec. Do not edit.

export interface AbortJobRequest {
  force?: boolean;
}

export type AbortReason = "user" | "superseded" | "no_connected_worker_can_build_required_systems";

export type AccessReason = "direct" | "team" | "owner" | "superuser";

export interface AccessRequest {
  active: boolean;
}

export type ActionConfig = {
  recipients: string[];
  subject_template?: string | null;
  type: "send_mail";
} | {
  url: string;
  token?: string | null;
  type: "send_web_request";
} | {
  generator?: PatchGeneratorKind;
  granularity?: PrGranularity;
  verify_gate?: VerifyGate;
  branch_pattern?: string;
  title_template?: string | null;
  body_template?: string | null;
  update_existing?: boolean;
  type: "open_pr";
} | {
  homeserver: string;
  room_id: string;
  access_token?: string | null;
  type: "send_matrix_message";
} | {
  webhook_url?: string | null;
  type: "send_slack_message";
} | {
  task: TaskId;
  type: "start_evaluation";
};

export interface ActionResponse {
  id: TaskActionId;
  name: string;
  action_type: string;
  config: Value;
  events: string[];
  active: boolean;
  last_fired_at?: string | null;
  last_delivery?: DeliveryListItem | null;
  created_by?: UserId | null;
  created_at: string;
  updated_at: string;
}

export interface Activity {
  days: ActivityDay[];
}

export interface ActivityDay {
  date: string;
  evaluations: number;
  failed: number;
}

export interface AddMemberRequest {
  user: string;
  role: string;
  add_as_member_immediately?: boolean;
}

export interface AddNixChannelRequest {
  name: string;
  url: string;
}

export interface AddRepositoryRequest {
  repository: string;
  git_host_connection?: GitHostConnectionId | null;
}

export interface AddTeamMemberRequest {
  user: string;
  role: TeamRole;
  add_as_member_immediately?: boolean;
}

export type AddUpstreamRequest = {
  cache_name: string;
  display_name?: string | null;
  mode?: CacheSubscriptionMode | null;
  type: "internal";
} | {
  display_name: string;
  url: string;
  public_key: string;
  http1_only?: boolean;
  never_copy_to_cache?: boolean;
  credential?: HttpUpstreamCredentialRequest | null;
  type: "http";
} | {
  url: string;
  remote_cache: string;
  public_key: string;
  display_name: string;
  mode?: CacheSubscriptionMode | null;
  api_key?: string | null;
  type: "gradient_proto";
};

export interface AdminStorageResponse {
  backend: NarStoreKind;
  nix_store?: NixStoreImportStatus | null;
  disk_total_bytes?: number | null;
  disk_free_bytes?: number | null;
  caches: CacheStorageSummary[];
  projects: ProjectStoredBytes[];
  tasks: TaskStoredBytes[];
  last_deep_gc?: DeepGarbageCollectionStats | null;
}

export interface AdminTaskDto {
  id: AdminTaskId;
  kind: string;
  status: string;
  created_at: string;
  started_at?: string | null;
  finished_at?: string | null;
  progress?: unknown;
  checkpoint?: string | null;
  error?: string | null;
  created_by?: UserId | null;
}

export type AdminTaskId = string;

export type AdminWorkerListEntry = WorkerConnection & {
  worker_id: string;
  display_name?: string | null;
  team?: WorkerOwningTeam | null;
  registrations: WorkerProjectRegistration[];
  projects: BoardProject[];
  live?: WorkerInfo | null;
  requested_by_admin: boolean;
  via?: ProxyWorker | null;
};

export interface AnswerCounts {
  done: number;
  total: number;
}

export interface AnswerGroup {
  answer_group_id: string;
  user?: string | null;
  created_at: string;
  undone_by?: string | null;
  undone_at?: string | null;
  release_scope: AnswerScope;
  other_releases: (string | null)[];
  answers: HistoryAnswer[];
}

export interface AnswerRequest {
  package: string;
  field: PackageField;
  question?: string | null;
  value: unknown;
  reason?: string | null;
}

export type AnswerScope = {
  type: "all_products";
} | {
  type: "this_release_only";
} | {
  below_version?: string | null;
  type: "this_release_and_later";
};

export type AnswerSummary = {
  text: string;
  type: "text";
} | {
  type: "no_version";
} | {
  type: "not_part_of_product";
} | {
  type: "no_other_packages";
} | {
  type: "lists_no_packages";
} | {
  type: "use_lock_file";
} | {
  type: "unread_lines_are_no_packages";
} | {
  name: string;
  type: "package";
} | {
  package_count: number;
  type: "packages";
} | {
  package_count: number;
  type: "uploaded_sbom";
} | {
  names: string[];
  type: "libraries";
};

export interface AnswersRequest {
  evaluation: EvaluationId | null;
  change_key?: string | null;
  answers: AnswerRequest[];
  other_release_ids?: ProductReleaseId[];
}

export type ApiId = string;

export interface ApiKeyCachePermission {
  cache: string;
  permissions: string[];
}

export interface ApiKeyInfo {
  id: string;
  name: string;
  managed: boolean;
  permissions: string[];
  cache_permissions: string[];
  projects: ProjectPermissions[];
  caches: ApiKeyCachePermission[];
  created_at: string;
  last_used_at?: string | null;
  expires_at?: string | null;
  revoked_at?: string | null;
  allowed_ips: string[];
  created_by?: string | null;
}

export interface ApiKeyPermissionsResponse {
  available_permissions: PermissionEntry[];
  availableCache: PermissionEntry[];
  server_wide_permissions: PermissionEntry[];
}

export interface ApiKeyRequest {
  name: string;
}

export interface ApiKeyVisibleProjectOrCacheWithPermissions {
  name: string;
  display_name: string;
  permissions: string[];
}

export interface ApiKeyVisibleProjectsAndCachesWithPermissionsResponse {
  projects: ApiKeyVisibleProjectOrCacheWithPermissions[];
  caches: ApiKeyVisibleProjectOrCacheWithPermissions[];
  create_project: boolean;
}

export interface ApproveSubscriptionRequest {
  mode?: CacheSubscriptionMode | null;
}

export interface ArtefactTree {
  evaluation: EvaluationId;
  created_at: string;
  entry_points: EntryPointArtefacts[];
}

export interface AssignDecisionView {
  at: string;
  worker_id: string;
  worker_name?: string | null;
  kind: number;
  winner?: string | null;
  candidates: DecisionCandidateView[];
}

export interface AssignedJobSchedulerReasoning {
  score: number;
  score_breakdown: unknown;
  worker_context: unknown;
  job_context: unknown;
  instance_context: unknown;
  candidates?: JobRefusal[] | null;
  running_build_packages: { [key: string]: string };
}

export type AttemptEndReason = "completed" | "failed" | "timeout" | "lost" | "aborted";

export type AttemptFailureReason = "SubstituteUnavailable" | "Oom" | "DiskFull" | "Network" | "BuilderCrash" | "BuilderNonzero" | "WallClockTimeout" | "SilentTimeout" | "InputsUnavailable" | "WorkerLost" | "NotEnoughResources";

export type AttemptOutcome = "Running" | "Built" | "Substituted" | "Failed" | "Aborted";

export interface AttemptSummary {
  dispatched_job_id?: string | null;
  substitute: boolean;
  outcome: number;
  reason?: number | null;
  failure_message?: string | null;
  created_at: string;
}

export type AttributeBuildLearningId = string;

export interface AttributeRulesResponse {
  id: AttributeBuildLearningId;
  attribute: string;
  branch: string;
  latest_is_failure: boolean;
  gradient_last_counted_at?: string | null;
  skippable_target_failures: number;
}

export interface AuditLogEntry {
  id: string;
  event: string;
  ip?: string | null;
  user_agent?: string | null;
  metadata?: unknown;
  created_at: string;
}

export interface AutoAddedTaskDefaults {
  wildcard: string[];
  report_status: boolean;
  triggers: TriggerConfig[];
}

export interface AverageLoadBucket {
  key: string;
  in_flight: number;
  capacity: number;
  workers: number;
}

export type BadgeStyle = "flat" | "flat-square";

export interface BaseCommitRequest {
  repository: string;
  commit: string;
}

export interface BeforeAfterValue {
  before?: string | null;
  after?: string | null;
}

export type Binary = string;

export interface BlobsResponse {
  uploaded: number;
  remaining: number;
}

export interface BoardCacheSnapshot {
  stats: BoardCacheStats;
  upstream: BoardUpstreamCacheStats;
}

export interface BoardCacheStats {
  totals: CacheTotals;
  traffic: SeriesPoint[];
  storage: SeriesPoint[];
  caches: BoardCacheTraffic[];
}

export interface BoardCacheTraffic {
  name: string;
  display_name: string;
  bytes: number;
  requests: number;
}

export interface BoardExecJob {
  id: string;
  project: string;
  entry_point: string;
  task: string;
  task_display_name: string;
  node_index: number;
  nodes: number;
}

export interface BoardFleetPoint {
  bucket_start: string;
  connected: number;
  draining: number;
  eval: number;
  network: number;
  build: number;
}

export interface BoardHealth {
  version: string;
  uptime_seconds: number;
  workers_connected: number;
  jobs_pending: number;
  jobs_active: number;
  cache_bytes: number;
  cache_packages: number;
  process: ProcessStat;
  http: HttpRouteStat[];
  rollup_lag_seconds?: number | null;
  latest_rollup_bucket?: string | null;
  draining: boolean;
  supervised: SupervisedLoop[];
  proto_sessions: number;
  pending_deliveries: number;
  failed_deliveries: number;
  hot_nar_cache: HotNarCacheHealth;
}

export interface BoardNetworkStats {
  nar_egress: SeriesPoint[];
  workers: WorkerNet[];
  http: HttpRouteStat[];
}

export interface BoardProject {
  id: string;
  name: string;
  display_name: string;
}

export interface BoardStorage {
  granularity: string;
  op_latency: LabelledSeries[];
  op_errors: LabelledSeries[];
  lane_fill: LabelledSeries[];
  send_stalls: LabelledSeries[];
  serve_queue: LabelledSeries[];
  serve_failures: LabelledSeries[];
}

export interface BoardUpstreamCache {
  upstream_id: string;
  display_name: string;
  url: string;
  avg_latency_ms?: number | null;
  hit_rate?: number | null;
  requests_total: number;
  latency: SeriesPoint[];
  hit_rate_series: SeriesPoint[];
}

export interface BoardUpstreamCacheStats {
  upstream_caches: BoardUpstreamCache[];
}

export interface BoardWorker {
  id?: string | null;
  name?: string | null;
  projects: BoardProject[];
  draining: boolean;
  assigned_jobs: number;
  max_concurrent_builds: number;
  eval: boolean;
  network: boolean;
  build: boolean;
  architectures: string[];
  cpu_usage_pct?: number | null;
  ram_free_mb?: number | null;
  ram_total_mb?: number | null;
  nix_store_free_mb?: number | null;
  base_dir_free_mb?: number | null;
  disk_almost_full: boolean;
  exec?: ExecOffer | null;
  via?: ProxyWorker | null;
}

export interface BuildAttemptResponse {
  number: number;
  outcome: AttemptOutcome;
  reason?: AttemptFailureReason | null;
  started_at?: string | null;
  finished_at?: string | null;
  worker?: string | null;
}

export interface BuildGraph {
  root: DerivationId;
  nodes: DependencyGraphNode[];
  edges: DependencyEdge[];
  truncated: boolean;
  truncated_node_ids: DerivationId[];
}

export interface BuildItem {
  id: BuildJobId;
  name: string;
  status: string;
  has_artefacts: boolean;
  updated_at: string;
  build_time_ms?: number | null;
  build_started_at?: string | null;
  dispatched_job?: DispatchedJobId | null;
  depth: number;
  prioritized: boolean;
  ifd: boolean;
  continued_in_evaluation?: ContinuedEvaluation | null;
  entry_points: string[];
  used_compile_cache: boolean;
}

export type BuildJobId = string;

export interface BuildProduct {
  file_type: string;
  subtype: string;
  name: string;
  path: string;
  size?: number | null;
}

export type BuildProductId = string;

export interface BuildProgress {
  phase: BuildProgressPhase;
  bytes_done: number;
  bytes_total?: number | null;
  paths_done: number;
  paths_total?: number | null;
}

export type BuildProgressPhase = "download" | "prefetch" | "upload";

export type BuildStatus = "Created" | "Queued" | "Building" | "Completed" | "FailedPermanent" | "Aborted" | "DependencyFailed" | "Substituted" | "FailedTransient" | "FailedTimeout" | "Skipped";

export interface BuildStatusCounts {
  completed: number;
  failed: number;
  building: number;
  queued: number;
  substituted: number;
  aborted: number;
  dependency_failed: number;
}

export interface BuildWithOutputs {
  id: BuildJobId;
  evaluation: EvaluationId;
  status: BuildStatus;
  derivation_path: string;
  architecture: string;
  worker?: string | null;
  dispatched_job?: DispatchedJobId | null;
  output: { [key: string]: string };
  prioritized: boolean;
  ifd: boolean;
  created_at: string;
  updated_at: string;
  progress?: BuildProgress | null;
  entry_points: string[];
  used_compile_cache: boolean;
}

export interface BusiestDay {
  day?: string;
  value?: number;
}

export interface BusiestTask {
  project?: RecapProject;
  task?: string | null;
  builds?: number;
}

export interface Cache {
  id: CacheId;
  name: string;
  display_name: string;
  description: string;
  active: boolean;
  priority: number;
  local_priority?: number | null;
  public_key: string;
  public: boolean;
  created_by?: UserId | null;
  created_at: string;
  managed: boolean;
  max_storage_gb: number;
  pull_through: boolean;
  owner_team?: TeamId | null;
}

export type CacheId = string;

export interface CacheMetricPoint {
  time: string;
  bytes: number;
  requests: number;
}

export interface CacheNameAndDisplayName {
  name: string;
  display_name: string;
}

export type CachePermission = "viewCache" | "readStore" | "writeStore" | "manageCacheSettings" | "manageCacheKeys" | "manageUpstreamCaches" | "manageCacheMembers" | "manageCacheRoles" | "manageCacheSubscriptions" | "deleteCache" | "manageCacheWebhooks" | "manageCacheNotices";

export interface CachePublicKeyHistory {
  public_key: string;
  created_at: string;
  retired: RetiredPublicKeyEntry[];
}

export interface CacheResponse {
  id: CacheId;
  name: string;
  display_name: string;
  description: string;
  active: boolean;
  priority: number;
  local_priority?: number | null;
  max_storage_gb: number;
  pull_through: boolean;
  public_key: string;
  public: boolean;
  created_by?: UserId | null;
  created_at: string;
  managed: boolean;
  owner_team?: TeamNameAndDisplayName | null;
  can_edit: boolean;
  permissions: CachePermission[];
  role?: string | null;
  public_caches_using_login: CacheNameAndDisplayName[];
}

export interface CacheRoleOwner {
  cache?: CacheId | null;
}

export interface CacheStatsResponse {
  total_bytes: number;
  total_nar_bytes: number;
  total_packages: number;
  storage_minutes: StorageMetricPoint[];
  storage_hours: StorageMetricPoint[];
  storage_days: StorageMetricPoint[];
  storage_weeks: StorageMetricPoint[];
  minutes: CacheMetricPoint[];
  hours: CacheMetricPoint[];
  days: CacheMetricPoint[];
  weeks: CacheMetricPoint[];
}

export interface CacheStorageSummary {
  id: CacheId;
  name: string;
  display_name: string;
  max_storage_gb: number;
  packages: number;
  bytes: number;
}

export interface CacheSubscriberItem {
  project: string;
  project_display_name: string;
  mode: CacheSubscriptionMode;
}

export interface CacheSubscribersResponse {
  projects: CacheSubscriberItem[];
  hidden: number;
}

export interface CacheSubscriptionItem {
  id: CacheId;
  name: string;
  display_name: string;
  public: boolean;
  mode: CacheSubscriptionMode;
  status: SubscriptionStatus;
  managed: boolean;
  sign_outputs: boolean;
  approvers: string[];
}

export type CacheSubscriptionMode = "ReadWrite" | "ReadOnly" | "WriteOnly";

export interface CacheTotals {
  bytes: number;
  nar_bytes: number;
  packages: number;
  bytes_sent_total: number;
  requests_total: number;
}

export type CacheUpstreamId = string;

export interface CachedPathPinStateChangeCount {
  pin_state_changed_path_count: number;
}

export interface CatalogEntry {
  name: string;
  durable: boolean;
}

export interface ChangeCustomLicenseRequest {
  name?: string | null;
  text?: string | null;
}

export interface ChangeLockFileParserRequest {
  name?: string | null;
  file_pattern?: string | null;
  pname?: string | null;
  settings?: TextLockReadSettings | null;
  wasm?: string | null;
}

export interface ChangeMemberRoleRequest {
  user: string;
  role: string;
}

export interface ChangeUserPasswordRequest {
  current_password: string;
  new_password: string;
}

export interface ChangedDependencies {
  added: string[];
  added_count: number;
  removed: string[];
  removed_count: number;
}

export interface ChangedFileCounts {
  added: number;
  removed: number;
  changed: number;
}

export interface ChangedFilePathFilter {
  include_paths?: string[];
  exclude_paths?: string[];
}

export interface ChangedPackage {
  name: string;
  version?: string | null;
  values: ChangedPackageValue[];
  files?: ChangedFileCounts | null;
  dependencies?: ChangedDependencies | null;
}

export type ChangedPackageField = "name" | "version" | "license" | "declared_license" | "creator" | "purl" | "cpe" | "source_url" | "delivery" | "dependencies" | "files";

export interface ChangedPackageValue {
  field: ChangedPackageField;
  before?: string | null;
  after?: string | null;
}

export type ChangedSbomPage = ReleaseSbomResponse & {
  all_packages_returned: boolean;
  removed_packages: string[];
};

export interface ChannelBranchEvaluation {
  id: EvaluationId;
  commit: string;
  status: EvaluationStatus;
  created_at: string;
  total_builds: number;
  failed_builds: number;
}

export interface ChannelUpdate {
  id: ChannelUpdateId;
  evaluation?: EvaluationId | null;
  commit: string;
  advanced_at: string;
  has_default_nix: boolean;
  tarball_url?: string | null;
}

export type ChannelUpdateId = string;

export interface ChannelUpdatePublishFailure {
  error: string;
  attempts: number;
  next_attempt_at: string;
  failed_at?: string | null;
}

export interface CheckCacheUrlRequest {
  url: string;
}

export interface CheckLockFileParserRequest {
  wasm: string;
}

export interface CheckRepositoryRequest {
  repository?: string | null;
}

export interface CheckUsernameRequest {
  username: string;
}

export interface ChunkReceived {
  received: number;
}

export interface CliDeviceAuthorizeRequest {
  user_code: string;
  allow_superuser?: boolean;
}

export interface CliDeviceDenyRequest {
  user_code: string;
}

export interface CliDeviceInfoResponse {
  user_code: string;
  expires_at: string;
  user_agent?: string | null;
  ip?: string | null;
  cli_and_browser_on_same_network: boolean;
}

export interface CliDevicePollRequest {
  device_code: string;
}

export interface CliDeviceStartResponse {
  device_code: string;
  user_code: string;
  verification_uri: string;
  verification_uri_complete: string;
  expires_in: number;
  interval: number;
}

export interface ClosureEdge {
  source: string;
  target: string;
}

export interface ClosureGraph {
  roots: string[];
  total_size_bytes?: number | null;
  node_count: number;
  edge_count: number;
  truncated: boolean;
  nodes: ClosureNode[];
  edges: ClosureEdge[];
}

export interface ClosureNode {
  id: string;
  name: string;
  path: string;
  nar_size?: number | null;
}

export interface ClusterJobDetail {
  id: string;
  kind: number;
  status: string;
  same_zone: boolean;
  attempts: number;
  retry_budget: number;
  created_at: string;
  updated_at: string;
  project: string;
  project_name: string;
  project_display_name: string;
  evaluation_id?: string | null;
  subject?: string | null;
  members: ClusterMemberView[];
  sub_jobs: ClusterSubJobView[];
}

export type ClusterJobId = string;

export interface ClusterMemberView {
  id: string;
  role: string;
  primary: boolean;
  eval_index?: number | null;
  exec_job?: BoardExecJob | null;
}

export interface ClusterSubJobView {
  id: string;
  member?: string | null;
  attempt: number;
  worker_id: string;
  worker_name?: string | null;
  dispatched_at: string;
  finished_at?: string | null;
  outcome?: string | null;
}

export type ColumnDelimiter = "whitespace" | {
  text: string;
};

export interface CommentJobRequest {
  text: string;
}

export interface Commit {
  id: CommitId;
  message: string;
  hash: number[];
  author?: UserId | null;
  author_name: string;
  project?: ProjectId | null;
  fetched_at?: string | null;
}

export interface CommitAttributeEvaluation {
  evaluation: EvaluationId;
  evaluation_status: EvaluationStatus;
  commit: string;
  build_status?: BuildStatus | null;
  store_path?: string | null;
}

export type CommitId = string;

export interface ComparedEvaluation {
  id: EvaluationId;
  commit: string;
}

export interface ComparedSbom {
  version: string;
  document_version: number;
}

export interface CompleteGitHostOAuthConnectionRequest {
  code: string;
  state: string;
}

export interface CompletedGitHostOAuthConnection {
  name: string;
  webhooks_installed: number;
}

export type ConcurrencyPolicy = "hard_abort" | "soft_abort" | "all" | "skip" | "auto";

export interface ConfiguredPathRule {
  attributes: string[];
  path: string;
  rule: PathChangeRule;
}

export interface ConnectedLoginProvider {
  id: string;
  label: string;
  connected: boolean;
  can_disconnect: boolean;
}

export type ConnectionDirection = "outbound" | "inbound";

export interface ConnectionFailure {
  reason: string;
  at: string;
  direction: ConnectionDirection;
  before_auth: boolean;
}

export interface ConnectionRequest {
  scope: ConnectionScope;
  team?: string | null;
  project?: string | null;
  token: string;
}

export interface ConnectionResponse {
  worker_id: string;
}

export type ConnectionScope = "team" | "project";

export interface ContinuedEvaluation {
  project?: string | null;
  evaluation?: EvaluationId | null;
  build?: BuildJobId | null;
  other_evaluation_finished: boolean;
}

export interface Counts {
  all: number;
  failing: number;
  starred: number;
}

export interface CreateActionRequest {
  name: string;
  config: ActionConfig;
  events?: string[];
  active?: boolean;
}

export interface CreateActionResponse {
  action: ActionResponse;
  token?: string | null;
}

export interface CreateApiKeyRequest {
  name: string;
  expires_in_days?: number | null;
  permissions?: string[];
  cache_permissions?: string[];
  projects?: ProjectPermissions[];
  caches?: ApiKeyCachePermission[];
  allowed_ips?: string[] | null;
}

export interface CreateFilePatternRequest {
  file_pattern: string;
  executable?: boolean;
  archive?: boolean;
}

export interface CreateFlakeInputOverrideRequest {
  input_name: string;
  url?: string | null;
}

export interface CreateGitHostConnectionRequest {
  name: IndexName;
  display_name?: string | null;
  git_host_type: string;
  base_url?: string | null;
  allowed_repository_hosts?: string[];
  access_token?: string | null;
  secret?: string | null;
  receives_events?: boolean;
  reports_status?: boolean;
  allowed_ips?: string[] | null;
  installation_id?: number | null;
  auto_add_project?: string | null;
  auto_add_task_defaults?: AutoAddedTaskDefaults | null;
}

export interface CreateLockFileParserRequest {
  name: string;
  file_pattern: string;
  pname?: string | null;
  settings?: TextLockReadSettings | null;
  wasm?: string | null;
}

export interface CreateNoticeRequest {
  level: NoticeSeverity;
  title: string;
  message?: string;
  show_from?: string | null;
  show_until?: string | null;
}

export type CreatePermission = "none" | "superusers" | "everyone";

export interface CreateProjectResponse {
  id: string;
  name: string;
  url: string;
  repository_task_name?: string | null;
}

export interface CreateProjectSshKeyRequest {
  name: string;
  public_key: string;
}

export interface CreatePullRequestRequest {
  title: string;
  body?: string | null;
  branch?: string | null;
  base?: string | null;
  patch: string;
  commit?: string | null;
}

export interface CreateRepositoryGrantRequest {
  project: string;
  repository_owner: string;
  repository_name?: string | null;
}

export interface CreateRoleRequest {
  name: IndexName;
  permissions: string[];
}

export interface CreateSshKeyRequest {
  name: string;
  public_key: string;
}

export interface CreateTriggerRequest {
  config: TriggerConfig;
  active?: boolean;
}

export interface CreateWebhookRequest {
  name: string;
  url: string;
  events?: string[];
  active?: boolean;
}

export interface CreateWebhookResponse {
  webhook: WebhookResponse;
  secret: string;
}

export interface CreatedEntityResponse {
  id: string;
  name: string;
  url: string;
}

export interface CreatorWithSource {
  name?: string | null;
  email_or_url: string;
  source: ValueOrigin;
}

export type CredentialSchemeItem = "basic" | "bearer";

export interface CustomLicenseCreateRequest {
  license_ref: string;
  name: string;
  text: string;
}

export type CustomLicenseId = string;

export interface CustomerPage {
  product: string;
  company?: string | null;
  security_contact?: string | null;
  report_encryption_key?: string | null;
  releases: PublishedSbomRelease[];
  more_releases: boolean;
}

export interface DashboardStats {
  cpu_time_ms?: number | null;
  cpu_time_ms_7d?: number | null;
  builds_completed: number;
  cache_size_bytes: number;
  workers: VisibleWorkerBuildSlotCounts;
  queue_wait_p50_ms: number;
}

export interface DebugInfoRedirect {
  archive: string;
  member: string;
}

export type DecisionCandidateView = JobEvaluationNames & {
  id: string;
  job_id: string;
  kind: number;
  project: string;
  build_id?: string | null;
  evaluation_id: string;
  subject?: string | null;
  exec_job?: BoardExecJob | null;
  score: number;
  won: boolean;
};

export interface DeepGarbageCollectionStats {
  nars_scanned?: number;
  orphan_nars_removed?: number;
  blobs_scanned?: number;
  orphan_blobs_removed?: number;
  logs_scanned?: number;
  orphan_logs_removed?: number;
}

export interface DeleteUserRequest {
  password?: string | null;
  confirm_username?: string | null;
}

export interface DeletedResponse {
  deleted: boolean;
}

export type DeliveryDetail_TaskActionDeliveryId = DeliveryListItem_TaskActionDeliveryId & {
  request_body: string;
  response_body?: string | null;
};

export type DeliveryDetail_WebhookDeliveryId = DeliveryListItem_WebhookDeliveryId & {
  request_body: string;
  response_body?: string | null;
};

export interface DeliveryListItem {
  id: TaskActionDeliveryId;
  event: string;
  success: boolean;
  response_status?: number | null;
  error_message?: string | null;
  duration_ms: number;
  delivered_at: string;
  can_resend?: boolean;
}

export interface DeliveryListItem_TaskActionDeliveryId {
  id: string;
  event: string;
  success: boolean;
  response_status?: number | null;
  error_message?: string | null;
  duration_ms: number;
  delivered_at: string;
  can_resend?: boolean;
}

export interface DeliveryListItem_WebhookDeliveryId {
  id: string;
  event: string;
  success: boolean;
  response_status?: number | null;
  error_message?: string | null;
  duration_ms: number;
  delivered_at: string;
  can_resend?: boolean;
}

export type DeliveryResult = "queued" | "skipped" | "no_matching_task" | "ignored" | "refused";

export interface DependencyEdge {
  source: DerivationId;
  target: DerivationId;
  kind?: DependencyUse;
}

export interface DependencyGraphNode {
  id: DerivationId;
  build?: BuildJobId | null;
  name: string;
  path: string;
  status?: string | null;
  build_time_ms?: number | null;
  build_started_at?: string | null;
}

export type DependencyUse = "runtime" | "build_time" | "source";

export interface DeployableOutput {
  newest?: CommitAttributeEvaluation | null;
  deployable?: CommitAttributeEvaluation | null;
  newer_run_in_progress: boolean;
}

export type DerivationId = string;

export interface DeviceClass {
  name: string;
  total: number;
  free: number;
}

export interface DeviceRequest {
  name: string;
  count: number;
}

export interface DispatchRequest {
  target?: string | null;
  system?: string | null;
  input_overrides?: InputOverrideBody[];
  run?: RunOptions | null;
  source?: BaseCommitRequest | null;
}

export interface DispatchResponse {
  evaluation: EvaluationId;
  task: TaskId;
  commit: CommitId;
  cache?: string | null;
}

export type DispatchedJobDetail = ReportGap & {
  id: string;
  kind: number;
  project: string;
  project_name: string;
  project_display_name: string;
  worker_id: string;
  worker_name?: string | null;
  can_open_worker_metrics_page: boolean;
  can_view_project: boolean;
  queued_at: string;
  dispatched_at: string;
  finished_at?: string | null;
  ready_at?: string | null;
  outcome?: string | null;
  phases: JobPhaseView[];
  build_id?: string | null;
  derivation_build_id?: string | null;
  derivations: JobDerivationView[];
  evaluation_id: string;
  evaluation?: JobEvaluationView | null;
  exec_job?: BoardExecJob | null;
  exec_attempt?: ExecJobAttemptView | null;
  cluster_job?: string | null;
  pname?: string | null;
  assigned_scheduler_reasoning?: AssignedJobSchedulerReasoning | null;
  previous_attempts: AttemptSummary[];
  retried_by?: string | null;
  passed_over: boolean;
  cpu_ram_phases: PhaseMeasurement[];
};

export type DispatchedJobId = string;

export type DispatchedJobSummary = JobEvaluationNames & {
  id: string;
  kind: number;
  project: string;
  worker_id: string;
  worker_name?: string | null;
  score?: number | null;
  dispatched_at: string;
  build_id?: string | null;
  evaluation_id: string;
  subject?: string | null;
  exec_job?: BoardExecJob | null;
  cluster_job?: string | null;
};

export interface DispatchedJobsResponse {
  jobs: DispatchedJobSummary[];
  other_running: number;
}

export type DisplayName = string;

export interface DrainingResponse {
  draining: boolean;
}

export interface DuplicateTaskRequest {
  name: IndexName;
  display_name: DisplayName;
  branch: string;
}

export interface DurationsHeatmap {
  times: string[];
  bands: HeatmapBand[];
}

export interface EffectiveConfigOption {
  group: string;
  field: string;
  flag: string;
  env?: string | null;
  value?: string | null;
  secret: boolean;
  source: ServerOptionValueSource;
}

export interface EmailResource {
  value: string;
  primary?: boolean;
}

export interface EntryPointArtefacts {
  attr: string;
  derivation: string;
  build_id: BuildJobId;
  outputs: OutputArtefacts[];
}

export interface EntryPointBrief {
  id: EntryPointId;
  eval: string;
  build_status: BuildStatus;
}

export type EntryPointId = string;

export interface EntryPointMetricPoint {
  evaluation_id: EvaluationId;
  build_id: BuildJobId;
  created_at: string;
  build_status: BuildStatus;
  build_time_ms?: number | null;
  output_size_bytes?: number | null;
  closure_size_bytes?: number | null;
  runtime_closure_size_bytes?: number | null;
  dependencies_count: number;
}

export interface EntryPointMetricsResponse {
  eval: string;
  keep_evaluations: number;
  points: EntryPointMetricPoint[];
}

export interface EntryPointSummary {
  id: EntryPointId;
  build_id: BuildJobId;
  derivation_path: string;
  eval: string;
  version: string | null;
  build_status: BuildStatus;
  has_artefacts: boolean;
  outputs: { [key: string]: string };
  architecture: string;
  build_time_ms?: number | null;
  build_started_at?: string | null;
  deps: BuildStatusCounts;
  deps_total: number;
  deps_counted?: boolean;
  failed_dependency_name?: string | null;
  failed_dependency_build_job_id?: BuildJobId | null;
  prioritized: boolean;
  ifd: boolean;
  created_at: string;
}

export interface ErrorResponseBody {
  error: boolean;
  code: string;
  message: string;
  missing_permissions?: string[];
  existing_release?: ProductReleaseId | null;
  published_sboms?: number | null;
}

export type EvalCapability = "network" | "secrets" | "eval" | "exec";

export interface EvaluateRequest {
  commit?: string | null;
  attr?: string | null;
  walk?: WalkMode | null;
}

export interface EvaluationAbortReplacementRetryPhaseStartsAndExpectedDuration {
  abort_reason?: AbortReason | null;
  aborted_by?: string | null;
  superseded_by?: EvaluationId | null;
  retry_of?: EvaluationId | null;
  phase_started_at: EvaluationPhaseStartTimestamps;
  expected_duration_ms?: number | null;
}

export type EvaluationAction = "abort" | "force_abort";

export interface EvaluationFailureSummary {
  compared_with?: ComparedEvaluation | null;
  packages: PackageCounts;
  failures: FailedBuildSummary[];
  failures_total: number;
  failed_attributes: FailedAttributeReport[];
  fixed: string[];
  fixed_total: number;
  unfinished_attributes: string[];
}

export type EvaluationId = string;

export type EvaluationMessageId = string;

export interface EvaluationMessageResponse {
  id: EvaluationMessageId;
  level: MessageLevel;
  message: string;
  source?: string | null;
  created_at: string;
  entry_points: EntryPointId[];
}

export interface EvaluationPhaseStartTimestamps {
  fetch?: string | null;
  eval_flake?: string | null;
  eval_derivation?: string | null;
  building?: string | null;
}

export type EvaluationProgress = {
  inputs: InputFetch[];
  kind: "fetching";
} | {
  thunks: number;
  kind: "evaluating";
};

export type EvaluationResponse = EvaluationAbortReplacementRetryPhaseStartsAndExpectedDuration & {
  id: EvaluationId;
  task?: TaskId | null;
  project_name: string;
  task_name?: string | null;
  task_display_name?: string | null;
  repository: string;
  commit: string;
  wildcard: string;
  only_evaluate: boolean;
  release_ready: boolean;
  status: EvaluationStatus;
  previous?: EvaluationId | null;
  next?: EvaluationId | null;
  created_at: string;
  started_at?: string | null;
  finished_at?: string | null;
  updated_at: string;
  error_count: number;
  warning_count: number;
  error?: string | null;
  entry_points: EntryPointBrief[];
  prioritized: boolean;
  trigger?: EvaluationTriggerSummary | null;
  triggered_by?: string | null;
  started_by_key?: StartedByKey | null;
  waiting_reason?: WaitingReason | null;
  progress?: EvaluationProgress | null;
  expected_thunks?: number | null;
  flake_generated?: boolean;
  pinned_channel_versions?: NixChannelPin[];
};

export type EvaluationStartKeyKind = "api_key" | "ssh_key";

export type EvaluationStatus = "Queued" | "EvaluatingFlake" | "EvaluatingDerivation" | "Building" | "Waiting" | "Completed" | "Failed" | "Aborted" | "Fetching";

export type EvaluationSummary = EvaluationAbortReplacementRetryPhaseStartsAndExpectedDuration & {
  id: EvaluationId;
  commit: string;
  commit_message?: string | null;
  status: EvaluationStatus;
  wildcard: string;
  trigger?: EvaluationTriggerSummary | null;
  triggered_by?: string | null;
  started_by_key?: StartedByKey | null;
  pr_number?: number | null;
  git_ref: string | null;
  release_ready: boolean;
  total_builds: number;
  builds: BuildStatusCounts;
  building_dependencies?: number;
  errors: number;
  warnings: number;
  dispatched_job?: DispatchedJobId | null;
  cluster_job?: ClusterJobId | null;
  prioritized: boolean;
  only_evaluate: boolean;
  created_at: string;
  started_at?: string | null;
  finished_at?: string | null;
  updated_at: string;
  progress?: EvaluationProgress | null;
  expected_thunks?: number | null;
  waiting_reason?: WaitingReason | null;
};

export interface EvaluationTriggerSummary {
  id: TaskTriggerId;
  type: TriggerType;
}

export interface ExecJobAttemptView {
  number: number;
  worker: string;
  started_at: string;
  program_started_at?: string | null;
  ended_at?: string | null;
  end_reason?: AttemptEndReason | null;
  message?: string | null;
}

export type ExecJobId = string;

export interface ExecJobLog {
  offset: number;
  log: string;
  total_bytes: number;
  next_offset: number;
}

export interface ExecJobMetricsResponse {
  attempt: number;
  attempt_open: boolean;
  requested_cpus: number;
  requested_memory_bytes: number;
  requested_disk_bytes: number;
  usable_memory_bytes?: number | null;
  usable_disk_bytes?: number | null;
  cpu_avg: number;
  cpu_max: number;
  ram_max_bytes: number;
  disk_max_bytes: number;
  points: ExecUsageChartPoint[];
}

export interface ExecJobNode {
  node: number;
  id: ExecJobId;
  status: ExecJobStatus;
  worker?: string | null;
  worker_name?: string | null;
  guest_address?: string | null;
  master_port?: number | null;
  attempts: ExecJobAttemptView[];
}

export interface ExecJobOutputView {
  path: string;
  size: number;
  content_type: string;
  created_at: string;
  updated_at: string;
}

export interface ExecJobPhaseView {
  name: string;
  attempt: number;
  finish_on_abort?: boolean;
  created_at: string;
}

export interface ExecJobPullRequestView {
  url: string;
  branch: string;
  number: number;
  git_host_connection: GitHostConnectionId;
  created_at: string;
}

export interface ExecJobResponse {
  id: ExecJobId;
  status: ExecJobStatus;
  entry_point: string;
  evaluation: EvaluationId;
  task: string;
  project: string;
  nodes: number;
  labels: string[];
  devices: DeviceRequest[];
  guest: GuestSize;
  architecture: string;
  mounts: string[];
  secrets: string[];
  network: boolean;
  ssh: boolean;
  ports: number[];
  image?: string | null;
  timeout_secs?: number | null;
  max_silent_secs?: number | null;
  retries: number;
  waiting_reason?: WaitingReason | null;
  message?: string | null;
  retries_left: number;
  depends_on?: string[] | null;
  keep_vm_running: boolean;
  abort_requested_at?: string | null;
  program_exit_code?: number | null;
  created_at: string;
  started_at?: string | null;
  finished_at?: string | null;
  worker?: string | null;
  worker_name?: string | null;
  dispatched_job?: DispatchedJobId | null;
  cluster_job?: ClusterJobId | null;
  attempts: ExecJobAttemptView[];
  node_jobs: ExecJobNode[];
  phases: ExecJobPhaseView[];
  timeline: JobPhaseView[];
  tokens: ExecJobTokenView[];
  started_evaluations: StartedEvaluationView[];
  outputs_size: number;
  latest_comment?: string | null;
  ssh_command?: string | null;
  forward_commands: string[];
}

export type ExecJobStatus = "queued" | "starting" | "running" | "completed" | "failed" | "aborted" | "created";

export interface ExecJobSummary {
  id: ExecJobId;
  entry_point: string;
  status: ExecJobStatus;
  waiting_reason?: WaitingReason | null;
  message?: string | null;
  nodes: number;
  labels: string[];
  devices: DeviceRequest[];
  depends_on?: string[] | null;
  keep_vm_running: boolean;
  abort_requested_at?: string | null;
  program_exit_code?: number | null;
  started_at?: string | null;
  last_phase?: string | null;
  end_reason?: AttemptEndReason | null;
  dispatched_job?: DispatchedJobId | null;
  cluster_job?: ClusterJobId | null;
}

export interface ExecJobTokenView {
  attempt: number;
  created_at: string;
  expires_at: string;
  revoked: boolean;
}

export interface ExecOffer {
  labels: string[];
  devices: DeviceClass[];
}

export interface ExecUnmet {
  architecture?: string | null;
  labels: string[];
  devices: DeviceRequest[];
  mounts: string[];
  nodes: number;
  custom_image: boolean;
  secrets?: string[];
  guest?: GuestSize;
  network?: boolean;
  ssh?: boolean;
  ports?: number[];
  unapproved_fork_vm_missing?: boolean;
  zone_workers_across_servers?: boolean;
}

export interface ExecUsageChartPoint {
  elapsed_ms: number;
  cpu_avg: number;
  cpu_max: number;
  ram_avg_bytes: number;
  ram_max_bytes: number;
  disk_max_bytes: number;
}

export interface ExpensiveBuild {
  build_id: string;
  project: string;
  project_slug: string;
  project_display_name: string;
  task_name: string;
  task_display_name: string;
  evaluation: string;
  name: string;
  build_time_ms: number;
  worker?: string | null;
  worker_name?: string | null;
}

export interface ExpensiveEval {
  evaluation: string;
  project: string;
  project_name: string;
  project_display_name: string;
  task_name: string;
  task_display_name: string;
  name: string;
  value: number;
  unit: string;
  worker: string;
  worker_name?: string | null;
}

export interface ExpensiveResource {
  derivation: string;
  project: string;
  project_slug: string;
  evaluation: string;
  name: string;
  value: number;
  unit: string;
  worker: string;
  worker_name?: string | null;
}

export interface FailedAttributeReport {
  attr: string;
  message: string;
  newly_failing: boolean;
}

export interface FailedAttributeSummary {
  eval: string;
  message: string;
}

export interface FailedBuildSummary {
  build_id: BuildJobId;
  name: string;
  derivation_path: string;
  architecture: string;
  status: BuildStatus;
  attributes: string[];
  blocked: string[];
  blocked_total: number;
  newly_failing: boolean;
}

export interface FilePatternUpdateRequest {
  executable?: boolean | null;
  archive?: boolean | null;
}

export type FileTree = {
  executable?: boolean;
  size: number;
  narOffset?: number | null;
  type: "regular";
} | {
  target: string;
  type: "symlink";
} | {
  entries: { [key: string]: FileTree };
  type: "directory";
};

export type Filter = "all" | "failing" | "starred";

export type FireOutcome = {
  evaluation_id: EvaluationId;
  outcome: "Created";
} | {
  outcome: "SkippedSameCommit";
} | {
  outcome: "SkippedConcurrency";
} | {
  outcome: "InputUpdateRunning";
} | {
  evaluation_ids: EvaluationId[];
  outcome: "InputUpdateStarted";
};

export interface FlakeGraphNode {
  path: string;
  parent?: string | null;
  name: string;
  kind: string;
  is_derivation: boolean;
  drv_path?: string | null;
}

export type FlakeInputOverrideId = string;

export interface FlakeInputOverrideOut {
  id: FlakeInputOverrideId;
  task: TaskId;
  input_name: string;
  url?: string | null;
  created_at: string;
  updated_at: string;
}

export interface GetUserSettingsResponse {
  username: string;
  name: string;
  email: string;
  pending_email?: string | null;
  is_oidc: boolean;
  has_password: boolean;
  login_providers: ConnectedLoginProvider[];
  managed: boolean;
}

export interface GitAccessReadiness {
  status: TaskRepositoryFetchStatus;
  tasks: ProjectTaskReadinessEntry[];
}

export type GitHostConnectionId = string;

export type GitHostConnectionOwner = {
  type: "instance";
} | {
  name: string;
  type: "team";
} | {
  name: string;
  type: "project";
};

export type GitHostConnectionRepositoryGrantId = string;

export type GitHostConnectionResponse = GitHostConnectionSummary & {
  has_secret: boolean;
  has_access_token: boolean;
  allowed_ips: string[];
  installation_id?: number | null;
  created_by?: UserId | null;
  created_at: string;
  generated_secret?: string | null;
};

export interface GitHostConnectionSummary {
  id: GitHostConnectionId;
  owner: GitHostConnectionOwner;
  name: string;
  display_name: string;
  git_host_type: string;
  base_url?: string | null;
  allowed_repository_hosts?: string[];
  receives_events: boolean;
  reports_status: boolean;
  can_manage?: boolean;
  managed?: boolean;
  account_login?: string | null;
  github_installation_id?: number | null;
  webhook_url?: string | null;
  access_token_expires_at?: string | null;
  access_token_refreshes_automatically?: boolean;
  oauth2_sign_in?: boolean;
  last_delivery?: IncomingWebhookDeliveryResponse | null;
  refused_signature_count?: number;
  last_refused_signature_at?: string | null;
  last_status_post?: TaskCommitStatusPostAttempt | null;
  task_count?: number;
  repository_fit?: RepositoryFit | null;
  auto_add_project?: string | null;
  auto_add_task_defaults?: AutoAddedTaskDefaults | null;
  pending_approval?: boolean;
}

export interface GitHostConnectionTaskResponse {
  id: TaskId;
  project: string;
  name: string;
  display_name: string;
  repository: string;
  report_status: boolean;
}

export interface GitHostConnectionTestResponse {
  success: boolean;
  account?: string | null;
  error?: string | null;
}

export interface GitHttpsCredentialResponse {
  id: ProjectGitHttpsCredentialId;
  host: string;
  username: string;
  updated_at: string;
}

export interface GitSshHostKeyResponse {
  id: ProjectSshHostKeyId;
  host: string;
  port: number;
  algorithm: string;
  fingerprint: string;
  public_key: string;
  learned_at: string;
  changed_at?: string | null;
  different_key_fingerprint?: string | null;
}

export interface GiteaOAuthAppConfig {
  git_host_type: string;
  instance_base_url: string;
}

export interface GithubAppManifestRequest {
  organization?: string | null;
}

export interface GithubAppManifestResponse {
  manifest: unknown;
  post_url: string;
  state: string;
}

export interface GradientCacheInfo {
  GradientVersion: string;
  GradientUrl: string;
}

export interface GradientCacheResponse {
  url?: string | null;
  remote_cache?: string | null;
}

export interface GradientCapabilities {
  core: boolean;
  federate: boolean;
  eval: boolean;
  build: boolean;
  cache: boolean;
  network: boolean;
  secrets: boolean;
  exec: boolean;
}

export interface GrantCacheRequest {
  team: string;
  role: string;
}

export interface GrantProjectRequest {
  team: string;
  role?: string | null;
  users?: boolean;
  workers?: boolean;
}

export type GraphDirection = "build_dependencies" | "same_evaluation_dependents";

export interface GroupMember {
  value: string;
  display?: string | null;
}

export interface GroupResource {
  schemas: string[];
  id: string;
  displayName: string;
  members: GroupMember[];
  meta: Meta;
}

export interface GuestSize {
  cpus: number;
  memory_mb: number;
  disk_mb: number;
}

export interface HardestWorkingWorkerMachineTime {
  name?: string | null;
  machine_time_ms?: number;
}

export type HashAlgorithm = "blake3" | "sha512" | "md5" | "sha1" | "sha384";

export interface HeatmapBand {
  band: string;
  counts: number[];
}

export interface HistoryAnswer {
  package: string;
  field: PackageField;
  question?: string | null;
  value: AnswerSummary;
  reason?: string | null;
  displayed_question?: OpenQuestion | null;
  full_typed_value?: unknown;
}

export interface HistoryBar {
  id: EvaluationId;
  status: EvaluationStatus;
  duration_ms?: number | null;
  created_at: string;
  started_at?: string | null;
  finished_at?: string | null;
}

export type HitKind = "project" | "task" | "cache" | "nar" | "commit";

export interface HotNarCacheHealth {
  entries: number;
  bytes: number;
  hits: number;
  misses: number;
  evictions: number;
}

export interface HttpRouteStat {
  method: string;
  route: string;
  count: number;
  avg_ms: number;
  errors: number;
}

export type HttpUpstreamCredentialRequest = {
  user: string;
  password: string;
  scheme: "basic";
} | {
  token: string;
  scheme: "bearer";
};

export type IncomingWebhookDeliveryId = string;

export interface IncomingWebhookDeliveryResponse {
  id: IncomingWebhookDeliveryId;
  event: string;
  status_code: number;
  result: DeliveryResult;
  detail?: string | null;
  repository?: string | null;
  tasks_scanned: number;
  queued: number;
  created_at: string;
}

export interface IncomingWebhookResponse {
  event: string;
  repository_urls: string[];
  tasks_scanned: number;
  queued: QueuedEvaluation[];
  skipped: SkippedTask[];
}

export type IndexName = string;

export interface InputFetch {
  name: string;
  state: InputFetchState;
  downloaded_bytes: number;
  expected_bytes: number;
}

export type InputFetchState = "Queued" | "Fetching" | "Done" | "Failed";

export interface InputOverrideBody {
  input_name: string;
  url: string;
}

export interface InviteItem {
  kind: InviteKind;
  token: string;
  scope: string;
  scope_display_name: string;
  role: string;
  invited_by: string;
  invited_by_display_name?: string | null;
  created_at: string;
  expires_at: string;
}

export type InviteKind = "project" | "cache" | "team";

export interface InviteTokenRequest {
  token: string;
}

export interface JobCountsResponse {
  pending: number;
  other_pending: number;
  running: number;
  other_running: number;
}

export interface JobDerivationView {
  build?: string | null;
  derivation_build: string;
  drv_path: string;
  pname?: string | null;
}

export interface JobEvaluationNames {
  project_name?: string | null;
  project_display_name?: string | null;
  task?: string | null;
  task_display_name?: string | null;
}

export interface JobEvaluationView {
  repository: string;
  commit: string;
  commit_message?: string | null;
  wildcard: string;
  status: EvaluationStatus;
  task?: string | null;
  task_display_name?: string | null;
}

export interface JobPhaseView {
  seq: number;
  parent_seq?: number | null;
  phase: string;
  start_ms: number;
  end_ms: number;
  paths: number;
  bytes: number;
}

export interface JobRefusal {
  rule?: string | null;
  kept_for_worker_id?: string | null;
  last_worker_id: string;
  refusing_worker_count: number;
  first_refused_at: string;
  last_refused_at: string;
}

export interface KeyOrWorkerWithAccessToProjectOrCache {
  kind: ResourceKind;
  id: string;
  name: string;
  team?: TeamNameAndDisplayName | null;
  created_by?: string | null;
  created_at: string;
  last_used_at?: string | null;
  managed: boolean;
}

export interface LabelledPoint {
  bucket_start: string;
  count: number;
  avg: number;
  max: number;
}

export interface LabelledSeries {
  label: string;
  points: LabelledPoint[];
}

export interface Latest {
  id: EvaluationId;
  status: EvaluationStatus;
  commit: string;
  created_at: string;
  waiting_reason?: WaitingReason | null;
}

export interface LicenseExpressionCount {
  expression: string;
  packages: number;
}

export interface LicenseLookupAnswer {
  package: string;
  license?: string | null;
  creator?: string | null;
  creator_repository?: string | null;
  retryable: boolean;
}

export interface LicenseLookupRequest {
  packages: string[];
}

export interface ListResponse_GroupResource {
  schemas: string[];
  totalResults: number;
  startIndex: number;
  itemsPerPage: number;
  Resources: ({
    schemas: string[];
    id: string;
    displayName: string;
    members: GroupMember[];
    meta: Meta;
  })[];
}

export interface ListResponse_UserResource {
  schemas: string[];
  totalResults: number;
  startIndex: number;
  itemsPerPage: number;
  Resources: ({
    schemas: string[];
    id: string;
    userName: string;
    externalId?: string | null;
    name: NameResource;
    displayName: string;
    emails: EmailResource[];
    active: boolean;
    meta: Meta;
  })[];
}

export interface LoadBucket {
  key: string;
  in_flight: number;
  capacity: number;
  workers: number;
}

export type LockColumnMeaning = "name" | "version" | {
  name_and_version: {
    separator: string;
  };
} | "license" | "creator" | "source" | "checksum" | "ignore";

export interface LockFileParser {
  id?: LockFileParserId | null;
  name: string;
  file_pattern: string;
  pname?: string | null;
  settings?: TextLockReadSettings | null;
  is_wasm: boolean;
  compile_refusal_reason?: string | null;
  built_in: boolean;
  managed: boolean;
}

export type LockFileParserId = string;

export interface LockFilePreview {
  lines: string[];
  packages: PreviewPackage[];
  package_count: number;
  unread_lines: number[];
  error?: string | null;
  guess: TextLockReadSettings;
}

export interface LockFilePreviewRequest {
  package: string;
  file: string;
  settings?: TextLockReadSettings | null;
}

export interface LogChunkIndex {
  total_chunks: number;
  total_lines: number;
  total_bytes: number;
  chunks: LogChunkMeta[];
}

export interface LogChunkMeta {
  index: number;
  line_start: number;
  line_count: number;
  byte_start: number;
  byte_len: number;
}

export interface LogSearchHit {
  line_number: number;
  chunk_index: number;
  byte_offset: number;
  preview: string;
}

export interface LoginProviderInfo {
  id: string;
  label: string;
}

export interface MakeCacheRequest {
  name: IndexName;
  display_name: DisplayName;
  description: string;
  priority: number;
  public?: boolean | null;
  local_priority?: number | null;
  max_storage_gb?: number | null;
  pull_through?: boolean | null;
  owner_team?: string | null;
}

export interface MakeEvaluationRequest {
  method: EvaluationAction;
}

export interface MakeLoginRequest {
  loginname: string;
  password: string;
  remember_me?: boolean;
}

export interface MakeProjectRequest {
  name?: IndexName | null;
  display_name?: DisplayName | null;
  description?: string;
  public?: boolean | null;
  hide_build_requests?: boolean | null;
  owner_team?: string | null;
  repository_url?: string | null;
}

export interface MakeTaskRequest {
  name?: IndexName | null;
  display_name?: DisplayName | null;
  description: string;
  repository: string;
  wildcard: string;
  concurrency?: ConcurrencyPolicy | null;
  wait_for_workers?: boolean | null;
  retry_failed_builds?: boolean | null;
  sign_outputs?: boolean | null;
  multi_node_evaluation?: boolean | null;
  exec_enabled?: boolean | null;
  restrict_evaluation_fetches?: boolean | null;
  extra_allowed_uri_prefixes?: string[] | null;
  auto_learn_wildcards?: string[] | null;
  enable_compile_cache?: boolean | null;
  triggers?: TriggerConfig[] | null;
  git_host_connection?: GitHostConnectionId | null;
  report_status?: boolean | null;
  kind?: TaskKind | null;
  channel_branch?: string | null;
}

export interface MakeTeamRequest {
  name: IndexName;
  display_name: DisplayName;
}

export interface MakeUserRequest {
  username: string;
  name: DisplayName;
  email: string;
  password: string;
}

export interface ManifestEntry {
  path: string;
  hash: string;
  size: number;
}

export interface ManifestRequest {
  project: string;
  files: ManifestEntry[];
}

export interface ManifestResponse {
  session: UploadSessionId;
  missing: string[];
}

export interface ManifestResult {
  id: number;
  slug: string;
  html_url: string;
  pem: string;
  webhook_secret: string;
  client_id: string;
  client_secret: string;
}

export interface ManufacturerRequest {
  name?: string | null;
  contact?: string | null;
  security_contact?: string | null;
  report_encryption_key?: string | null;
  signing_cache?: string | null;
}

export interface ManufacturerResponse {
  name?: string | null;
  contact?: string | null;
  security_contact?: string | null;
  report_encryption_key?: string | null;
  signing_cache?: string | null;
  managed: boolean;
}

export interface MemberItem {
  id: string;
  user_display_name?: string | null;
  name: string;
}

export type MessageLevel = "Error" | "Warning" | "Notice";

export interface Meta {
  resourceType: string;
}

export interface MetricMeta {
  key: string;
  kind: string;
  unit: string;
  dimensions: string[];
}

export interface MetricPoint {
  bucket_start: string;
  count: number;
  sum: number;
  min: number;
  max: number;
  avg: number;
}

export interface MissingNarsRequest {
  hashes: string[];
}

export interface MissingNarsResponse {
  missing: string[];
  accepts_parallel_chunks?: boolean;
}

export interface MostBuiltProject {
  project?: RecapProject;
  builds?: number;
}

export interface NameRequest {
  formatted?: string | null;
  givenName?: string | null;
  familyName?: string | null;
}

export interface NameResource {
  formatted: string;
}

export interface NarAvailable {
  available: boolean;
}

export interface NarDetail {
  hash: string;
  store_path: string;
  package: string;
  nar_size?: number | null;
  file_size?: number | null;
  file_hash?: string | null;
  nar_hash?: string | null;
  references: string[];
  deriver?: string | null;
  ca?: string | null;
  created_at: string;
  last_fetched_at?: string | null;
  fetch_count: number;
  signed: boolean;
  pinned_at?: string | null;
  pinned_by_username?: string | null;
  retaining_project_tasks: ProjectTaskKeepingPath[];
  retaining_project_tasks_truncated: boolean;
  extra_nar_hashes: NarHash[];
  file_hashes: NarFileHashes[];
  file_hashes_truncated: boolean;
}

export interface NarFileHashes {
  file_path: string;
  hashes: NarHash[];
}

export interface NarHash {
  algorithm: HashAlgorithm;
  digest: string;
}

export interface NarList {
  version: number;
  root: FileTree;
}

export interface NarStats {
  total_nars: number;
  total_nar_size: number;
  total_file_size: number;
  last_uploaded_at?: string | null;
  oldest_fetched_at?: string | null;
}

export type NarStoreKind = "file" | "s3" | "nix-store";

export interface NarSummary {
  hash: string;
  store_path: string;
  package: string;
  nar_size?: number | null;
  file_size?: number | null;
  created_at: string;
  last_fetched_at?: string | null;
  pinned_at?: string | null;
  pinned_by_username?: string | null;
  signed: boolean;
}

export interface NarUploadForm {
  narinfo: NarinfoPart;
  nar: string;
}

export interface NarinfoPart {
  store_path: string;
  file_hash: string;
  file_size: number;
  nar_size: number;
  nar_hash: string;
  references?: string[];
  deriver?: string | null;
  ca?: string | null;
}

export interface NewestPublishedDocument {
  document_version: number;
  published_at: string;
  open_questions: number;
}

export interface NixCacheInfo {
  WantMassQuery: boolean;
  StoreDir: string;
  Priority: number;
}

export interface NixChannelPin {
  name: string;
  url: string;
  locked_url: string;
  nar_hash: string;
  last_modified: number;
}

export interface NixPathInfo {
  StorePath: string;
  URL: string;
  Compression: string;
  FileHash?: string | null;
  FileSize?: number | null;
  NarHash: string;
  NarSize: number;
  References: string[];
  Deriver?: string | null;
  Sig: string[];
  CA?: string | null;
}

export interface NixRealisation {
  outPath: string;
  signatures: string[];
}

export interface NixStoreImportStatus {
  waiting: number;
  blocked: number;
  oldest_waiting_since?: string | null;
  latest_error?: string | null;
}

export type NoticeId = string;

export interface NoticePatch {
  level?: NoticeSeverity | null;
  title?: string | null;
  message?: string | null;
  show_from?: string | null;
  show_until?: string | null;
}

export interface NoticeResponse {
  id: NoticeId;
  scope: NoticeScope;
  level: NoticeSeverity;
  title: string;
  message: string;
  show_from: string;
  show_until?: string | null;
  created_by?: string | null;
  created_at: string;
  updated_at: string;
}

export type NoticeScope = "server" | "project" | "cache";

export type NoticeSeverity = "info" | "warning" | "urgent";

export interface OpenQuestion {
  package: string;
  kind: OpenQuestionKind;
  field: PackageField;
  question?: string | null;
  file?: string | null;
  has_lock_file: boolean;
  suggestions: SuggestedAnswer[];
  suggestions_differ: boolean;
  other_package_ids: string[];
  same_license_file: string[];
  missing_dependency_names: string[];
  release_scope: AnswerScope;
}

export type OpenQuestionKind = {
  type: "manufacturer";
} | {
  type: "missing_license";
} | {
  type: "missing_creator";
} | {
  type: "unknown_lock_file";
} | {
  error: string;
  type: "failed_lock_file";
} | {
  type: "lock_file_too_large";
} | {
  type: "subfolder_lock_file_lists_program";
} | {
  type: "program_without_package_list";
} | {
  lock_files: number;
  programs: number;
  lock_file_paths: string[];
  program_paths: string[];
  type: "remaining_source_folder_files";
} | {
  libraries: string[];
  unreadable_libraries: string[];
  type: "static_libraries_linked";
} | {
  type: "source_unavailable";
} | {
  type: "checksum_unavailable";
} | {
  type: "required_software_not_delivered";
} | {
  type: "missing_version";
} | {
  type: "corrected_source_differs";
} | {
  type: "added_packages_need_review";
};

export interface OutputArtefacts {
  name: string;
  store_path: string;
  products: ProductArtefact[];
}

export interface PackageCounts {
  total: number;
  built: number;
  failed: number;
  blocked: number;
  unfinished: number;
}

export type PackageField = "name" | "license" | "declared_license" | "creator" | "version" | "purl" | "cpe" | "source_url" | "contents" | "included" | "added_packages";

export interface PackageFile {
  path: string;
  size: number;
  executable: boolean;
  archive: boolean;
  sha512?: string | null;
}

export interface PackageLicenseFile {
  path: string;
  text: string;
}

export interface PackageRow {
  id: string;
  name: string;
  version?: string | null;
  license?: string | null;
  creator?: string | null;
  depends_on: string[];
  question_count: number;
  delivered: boolean;
  from_product_settings: boolean;
  license_lookup_available: boolean;
  dependencies_unknown: boolean;
  lacks_cpe_and_registry: boolean;
}

export interface PackageValueWithSource {
  value: string;
  source: ValueOrigin;
}

export interface PackageVersion {
  name: string;
  version?: string | null;
}

export interface PackagesWithChange {
  field: ChangedPackageField;
  change: ValueChange;
  count: number;
}

export interface PaginatedBuilds {
  builds: BuildItem[];
  total: number;
  active_count: number;
}

export interface PaginatedEntryPoints {
  entry_points: EntryPointSummary[];
  total: number;
  failed_attributes: FailedAttributeSummary[];
  skipped_attributes: string[];
}

export interface Paginated_AuditLogEntry {
  items: AuditLogEntry[];
  total: number;
  page: number;
  per_page: number;
}

export interface Paginated_Cache {
  items: Cache[];
  total: number;
  page: number;
  per_page: number;
}

export interface Paginated_NarSummary {
  items: NarSummary[];
  total: number;
  page: number;
  per_page: number;
}

export interface Paginated_ProjectSummary {
  items: ProjectSummary[];
  total: number;
  page: number;
  per_page: number;
}

export interface Paginated_PublicProjectSummary {
  items: PublicProjectSummary[];
  total: number;
  page: number;
  per_page: number;
}

export interface Paginated_SessionInfo {
  items: SessionInfo[];
  total: number;
  page: number;
  per_page: number;
}

export interface Paginated_TaskResponse {
  items: TaskResponse[];
  total: number;
  page: number;
  per_page: number;
}

export interface PasswordResetRequest {
  loginname: string;
}

export interface PatchApiKeyRequest {
  name?: string | null;
  permissions?: string[] | null;
  cache_permissions?: string[] | null;
  projects?: ProjectPermissions[] | null;
  caches?: ApiKeyCachePermission[] | null;
  allowed_ips?: string[] | null;
}

export interface PatchCacheGrantRequest {
  role: string;
}

export interface PatchCacheRequest {
  name?: IndexName | null;
  display_name?: string | null;
  description?: string | null;
  priority?: number | null;
  local_priority?: number | null;
  max_storage_gb?: number | null;
  pull_through?: boolean | null;
  owner_team?: string | null;
}

export type PatchGeneratorKind = "flake_lock" | "exec_tree";

export interface PatchGitHostConnectionRequest {
  name?: IndexName | null;
  display_name?: string | null;
  git_host_type?: string | null;
  base_url?: string | null;
  allowed_repository_hosts?: string[] | null;
  secret?: string | null;
  access_token?: string | null;
  allowed_ips?: string[] | null;
  receives_events?: boolean | null;
  reports_status?: boolean | null;
  auto_add_project?: string | null;
  auto_add_task_defaults?: AutoAddedTaskDefaults | null;
}

export type PatchHttpUpstreamCredentialRequest = {
  user: string;
  password: string;
  scheme: "basic";
} | {
  token: string;
  scheme: "bearer";
} | {
  scheme: "none";
};

export interface PatchOperation {
  op: string;
  path?: string | null;
  value?: unknown;
}

export interface PatchProjectGrantRequest {
  role?: string | null;
  users?: boolean | null;
  workers?: boolean | null;
}

export interface PatchProjectNixChannelRequest {
  url: string;
}

export interface PatchProjectRepositoryGitHostRequest {
  git_host_connection: GitHostConnectionId | null;
}

export interface PatchProjectRequest {
  name?: IndexName | null;
  display_name?: string | null;
  description?: string | null;
  hide_build_requests?: boolean | null;
  allow_exec_in_build_requests?: boolean | null;
  enable_nix_channels?: boolean | null;
  git_credential_hosts?: string[] | null;
  owner_team?: string | null;
}

export interface PatchRequest {
  Operations: PatchOperation[];
}

export interface PatchRoleRequest {
  name?: IndexName | null;
  permissions?: string[] | null;
}

export interface PatchTaskRequest {
  name?: IndexName | null;
  display_name?: string | null;
  description?: string | null;
  repository?: string | null;
  wildcard?: string | null;
  keep_evaluations?: number | null;
  concurrency?: ConcurrencyPolicy | null;
  wait_for_workers?: boolean | null;
  retry_failed_builds?: boolean | null;
  sign_outputs?: boolean | null;
  multi_node_evaluation?: boolean | null;
  exec_enabled?: boolean | null;
  only_evaluate?: boolean | null;
  restrict_evaluation_fetches?: boolean | null;
  extra_allowed_uri_prefixes?: string[] | null;
  auto_learn_wildcards?: string[] | null;
  enable_compile_cache?: boolean | null;
  skip_path_rules?: ConfiguredPathRule[] | null;
  kind?: TaskKind | null;
  channel_branch?: string | null;
}

export interface PatchTeamRequest {
  display_name?: DisplayName | null;
  new_project_users?: boolean | null;
  new_project_workers?: boolean | null;
  new_project_role?: string | null;
  oidc_group?: string | null;
  scim_group?: string | null;
}

export interface PatchUpstreamRequest {
  display_name?: string | null;
  mode?: CacheSubscriptionMode | null;
  url?: string | null;
  remote_cache?: string | null;
  public_key?: string | null;
  http1_only?: boolean | null;
  never_copy_to_cache?: boolean | null;
  active?: boolean | null;
  credential?: PatchHttpUpstreamCredentialRequest | null;
}

export interface PatchUserSettingsRequest {
  username?: string | null;
  name?: DisplayName | null;
  email?: string | null;
  current_password?: string | null;
}

export interface PatchWorkerRequest {
  active?: boolean | null;
  display_name?: string | null;
  enable_network?: boolean | null;
  enable_secrets?: boolean | null;
  enable_exec?: boolean | null;
  enable_eval?: boolean | null;
  enable_build?: boolean | null;
  can_manage_workers?: boolean | null;
  max_added_workers?: number | null;
  draining?: boolean | null;
}

export type PathChangeRule = "decide_from_learned_results" | "always_build_attribute_on_path_change" | "ignore_path_changes";

export interface PathRule {
  path: string;
  rule: PathChangeRule;
  from_task: boolean;
  count_children_separately: boolean;
  successful_changes_since_failure: number;
  successful_builds_before_skip?: number | null;
  skip_build_now: boolean;
  path_build_break_count: number;
  last_build_failure_time?: string | null;
}

export interface PendingForkCommit {
  id: PullRequestApprovalId;
  pr_number: number;
  author: string;
  commit: string;
  commit_message?: string | null;
  created_at: string;
}

export interface PendingInstallation {
  github_installation_id: number;
  account_login?: string | null;
  created_at: string;
}

export interface PendingInvitationItem {
  user: string;
  name: string;
  role: string;
  created_at: string;
  expires_at: string;
}

export interface PendingJobDetail {
  pending_job?: PendingJobSummary | null;
  dispatched_job_id?: string | null;
  evaluation_id: string;
  project_name: string;
}

export type PendingJobSummary = JobEvaluationNames & {
  kind: number;
  project: string;
  evaluation_id: string;
  build_id?: string | null;
  queued_at: string;
  dependency_count: number;
  subject?: string | null;
  exec_job?: BoardExecJob | null;
  cluster_job?: string | null;
  commit?: string | null;
  commit_message?: string | null;
  waiting_reason?: WaitingReason | null;
  permissions: Permission[];
};

export interface PendingJobsResponse {
  jobs: PendingJobSummary[];
  other_pending: number;
}

export interface PendingUserDecisionsResponse {
  invites: InviteItem[];
  subscription_requests: SubscriptionRequestItem[];
  team_requests: TeamGrantRequestInboxEntry[];
}

export type Permission = "viewProject" | "manageProjectSettings" | "deleteProject" | "manageMembers" | "manageRoles" | "manageIntegrations" | "manageActions" | "manageWorkers" | "manageSubscriptions" | "manageSshKey" | "createTask" | "editTask" | "triggerEvaluation" | "manageTriggers" | "manageWebhooks" | "openJobTerminal" | "runExecJob" | "manageNotices" | "manageProjectApiAndLoginKeys" | "useSecrets" | "editProducts" | "createProject" | "readSuperuser" | "writeSuperuser";

export interface PermissionEntry {
  id: string;
  mutating: boolean;
  permission_explanation: string;
}

export interface PersonAccessReason {
  kind: AccessReason;
  team?: TeamNameAndDisplayName | null;
  role?: string | null;
  applies: boolean;
  managed: boolean;
}

export interface PersonWithAccessToProjectOrCache {
  user: string;
  user_display_name: string;
  role?: string | null;
  permissions: string[];
  reasons: PersonAccessReason[];
}

export interface PhaseMeasurement {
  duration_ms: number;
  avg_millicores: number;
  peak_ram_mb: number;
}

export type PrGranularity = "per_run" | "per_input";

export interface PreviewPackage {
  name: string;
  version: string;
  license?: string | null;
  creator?: string | null;
  dependencies: string[];
}

export interface ProcessStat {
  resident_memory_bytes: number;
  virtual_memory_bytes: number;
  open_fds: number;
  max_fds: number;
  cpu_seconds_total: number;
  threads: number;
}

export interface ProductArtefact {
  id: BuildProductId;
  type: string;
  subtype: string;
  name: string;
  path: string;
  size?: number | null;
}

export type ProductId = string;

export type ProductReleaseId = string;

export interface ProductReleasesResponse {
  releases: ReleaseSummary[];
  more_releases: boolean;
}

export interface ProductRequest {
  name?: string | null;
  packages?: string[] | null;
  tag_patterns?: string[] | null;
  next_release_branch?: string | null;
  publish_only_when_complete?: boolean | null;
  attach_to_git_host_release?: boolean | null;
  public_page?: boolean | null;
}

export interface ProductResponse {
  id: ProductId;
  name: string;
  customer_url: string;
  packages: string[];
  tag_patterns: string[];
  next_release_branch?: string | null;
  publish_only_when_complete: boolean;
  attach_to_git_host_release: boolean;
  public_page: boolean;
  managed: boolean;
  builds_tags: boolean;
  builds_next_release_branch: boolean;
  receives_git_host_events: boolean;
  releases: ReleaseSummary[];
  more_releases: boolean;
  has_published_sbom: boolean;
}

export interface ProjectFilePattern {
  file_pattern: string;
  executable: boolean;
  archive: boolean;
  managed: boolean;
}

export type ProjectGitHttpsCredentialId = string;

export type ProjectGitRepositoryId = string;

export type ProjectId = string;

export interface ProjectLicense {
  id: CustomLicenseId;
  license_ref: string;
  name: string;
  text: string;
  managed: boolean;
}

export interface ProjectNixChannelSummary {
  name: string;
  url: string;
  tarball_url: string;
  managed: boolean;
  created_by?: string | null;
  created_at: string;
}

export interface ProjectPermissions {
  project: string;
  permissions: string[];
}

export interface ProjectProduct {
  id: ProductId;
  name: string;
  task: string;
  task_display_name: string;
  next_release_branch?: string | null;
  builds_next_release_branch: boolean;
  newest_release?: ReleaseSummary | null;
  next_release?: ReleaseSummary | null;
  older_releases_to_fix: number;
}

export interface ProjectReadinessResponse {
  ready: boolean;
  workers: ProjectReadinessWorkers;
  cache: ProjectSubscriptionReadinessCache;
  repository: GitAccessReadiness;
}

export interface ProjectReadinessWorkers {
  ready: boolean;
  registered: number;
  teams: TeamReadinessEntry[];
  teams_granted_without_workers: TeamReadinessEntry[];
  teams_you_can_grant: TeamReadinessEntry[];
}

export interface ProjectResponse {
  id: ProjectId;
  name: string;
  display_name: string;
  description: string;
  public_key?: string | null;
  public: boolean;
  hide_build_requests: boolean;
  allow_exec_in_build_requests: boolean;
  enable_nix_channels: boolean;
  git_credential_hosts: string[] | null;
  has_products: boolean;
  managed: boolean;
  owner_team?: TeamNameAndDisplayName | null;
  created_by?: UserId | null;
  created_at: string;
  role?: string | null;
  permissions: Permission[];
}

export interface ProjectRoleOwner {
  project?: ProjectId | null;
}

export interface ProjectSecretSummary {
  name: string;
  updated_at: string;
  updated_by?: string | null;
  managed: boolean;
}

export type ProjectSshHostKeyId = string;

export interface ProjectSshKey {
  id: SshKeyId;
  name: string;
  fingerprint: string;
  permissions: string[];
  created_at: string;
  last_used_at?: string | null;
  created_by?: string | null;
}

export interface ProjectStoredBytes {
  project: BoardProject;
  packages: number;
  bytes: number;
}

export interface ProjectSubscriptionReadinessCache {
  ready: boolean;
  subscriptions: CacheSubscriptionItem[];
}

export interface ProjectSummary {
  id: ProjectId;
  name: string;
  display_name: string;
  description: string;
  public_key?: string | null;
  public: boolean;
  hide_build_requests: boolean;
  allow_exec_in_build_requests: boolean;
  enable_nix_channels: boolean;
  managed: boolean;
  owner_team?: TeamNameAndDisplayName | null;
  created_by?: UserId | null;
  created_at: string;
  running_evaluations: number;
  waiting_evaluations: number;
  role?: string | null;
  permissions: Permission[];
}

export interface ProjectTaskKeepingPath {
  project: string;
  project_display_name: string;
  task: string;
  task_display_name: string;
}

export interface ProjectTaskReadinessEntry {
  name: string;
  display_name: string;
  status: TaskRepositoryFetchStatus;
  error?: string | null;
}

export interface ProjectTaskRepositorySummary {
  id: ProjectGitRepositoryId;
  repository: string;
  git_host_connection?: GitHostConnectionId | null;
  git_host_connection_display_name?: string | null;
  sync_on_push: boolean;
  managed: boolean;
  created_by?: string | null;
  created_at: string;
  last_applied_commit_hash?: string | null;
  gradient_sync_finished_at?: string | null;
  last_sync_failed: boolean;
  last_sync_error?: string | null;
  last_failed_commit_hash?: string | null;
  tasks: RepositoryTask[];
}

export type ProjectWorkerEntry = WorkerConnection & {
  worker_id: string;
  display_name: string;
  registered_at: string;
  active: boolean;
  url?: string | null;
  created_by?: UserId | null;
  enable_network: boolean;
  enable_secrets: boolean;
  enable_exec: boolean;
  enable_eval: boolean;
  enable_build: boolean;
  can_manage_workers: boolean;
  max_added_workers: number;
  team?: string | null;
  team_display_name?: string | null;
  gradient_ci: boolean;
  live?: WorkerLiveInfo | null;
  requested_by_admin: boolean;
  via?: ProxyWorker | null;
};

export interface ProtocolProbe {
  ok: boolean;
  status?: number | null;
  latency_ms: number;
  error?: string | null;
}

export interface ProxyWorker {
  worker_id: string;
  display_name: string;
}

export interface PublicProjectSummary {
  id: ProjectId;
  name: string;
  display_name: string;
  description: string;
  created_at: string;
}

export interface PublishSbomRequest {
  reason?: string | null;
  commit?: string | null;
  evaluation?: EvaluationId | null;
  change_key?: string | null;
}

export interface PublishSbomsRequest {
  releases: ProductReleaseId[];
  seen_releases?: SeenRelease[];
  reason?: string | null;
}

export interface PublishedSbom {
  document_version: number;
  published_at: string;
  published_by?: string | null;
  published_by_key?: string | null;
  complete: boolean;
  open_questions: number;
  unknown_dependency_package_count: number;
  reason?: string | null;
  cyclonedx_signature?: string | null;
  spdx_signature?: string | null;
  public_key?: string | null;
  build_git_tag_name?: string | null;
  attachment_status?: ReleaseAttachmentStatus | null;
  attachment_message?: string | null;
  attachment_url?: string | null;
  changes?: PublishedSbomChanges | null;
  previous_release_version?: string | null;
}

export interface PublishedSbomChanges {
  added: PackageVersion[];
  added_count: number;
  removed: PackageVersion[];
  removed_count: number;
  changed: ChangedPackage[];
  changed_count: number;
  packages_by_change: PackagesWithChange[];
  manufacturer?: BeforeAfterValue | null;
  security_contact?: BeforeAfterValue | null;
  exchange_reason?: BeforeAfterValue | null;
  license_texts_changed: boolean;
}

export type PublishedSbomFile = "cyclonedx" | "cyclonedx.sig" | "spdx" | "spdx.sig";

export interface PublishedSbomRelease {
  id: ProductReleaseId;
  version: string;
  document_version: number;
  published_at: string;
  complete: boolean;
  open_questions: number;
  unknown_dependency_package_count: number;
  reason?: string | null;
  cyclonedx_signature?: string | null;
  spdx_signature?: string | null;
  public_key?: string | null;
}

export interface PublishedSbomVersion {
  id: ReleasedSbomId;
  version: string;
  document_version: number;
  published_at: string;
}

export type PullRequestApprovalId = string;

export interface PullRequestResponse {
  url: string;
  number: number;
  branch: string;
}

export interface PutProjectSecretRequest {
  value: string;
}

export interface QueueSummary {
  building: number;
  queued: number;
}

export interface QueuedEvaluation {
  task_id: TaskId;
  task_name: string;
  project: string;
  evaluation_id: EvaluationId;
}

export interface Rail {
  projects: RailProject[];
  caches: RailCache[];
}

export interface RailCache {
  name: string;
  display_name: string;
  starred: boolean;
  nar_count: number;
}

export interface RailProject {
  name: string;
  display_name: string;
  starred: boolean;
  tier: Tier;
  status?: EvaluationStatus | null;
  task_count: number;
  tasks?: RailTask[] | null;
}

export interface RailTask {
  name: string;
  display_name: string;
  status?: EvaluationStatus | null;
}

export interface ReadableFileNamesResponse {
  file_names: string[];
}

export interface RecapBuildRecord {
  kind?: YearlyBuildRecordMetric;
  value?: number;
  derivation_name?: string | null;
  project?: RecapProject | null;
  recorded_at?: string;
}

export interface RecapProject {
  id?: ProjectId | null;
  name?: string | null;
  display_name?: string | null;
  public?: boolean;
}

export interface RegisterWorkerRequest {
  url?: string | null;
  display_name: string;
  enable_network?: boolean;
  enable_secrets?: boolean;
  enable_exec?: boolean;
  enable_eval?: boolean;
  enable_build?: boolean;
  can_manage_workers?: boolean;
  max_added_workers?: number;
}

export interface RegistryPage {
  registry: string;
  address: string;
}

export type ReleaseAttachmentStatus = "Waiting" | "NoRelease" | "Attached" | "Failed";

export interface ReleasePatchRequest {
  version?: string | null;
  evaluation?: EvaluationId | null;
  packages?: string[] | null;
  reason?: string | null;
}

export type ReleaseProduct = {
  existing: ProductId;
} | {
  new: ProductRequest;
};

export type ReleaseReadFailure = "NotBuilt" | "FilesNotReadable" | "ReadingError";

export interface ReleaseRequest {
  product: ReleaseProduct;
  version: string;
  evaluation: EvaluationId;
  packages: string[];
}

export interface ReleaseSbomProgress {
  licenses: AnswerCounts;
  creators: AnswerCounts;
  contents: AnswerCounts;
}

export interface ReleaseSbomResponse {
  evaluation?: EvaluationId | null;
  change_key?: string | null;
  state: ReleaseState;
  packages_being_read: boolean;
  license_lookup_host?: string | null;
  product_license?: string | null;
  totals: ReleaseSbomProgress;
  licenses: LicenseExpressionCount[];
  questions: OpenQuestion[];
  roots: string[];
  packages: PackageRow[];
  unread_lock_files: string[];
  release_scope: AnswerScope;
  releases_by_version: ReleaseVersion[];
}

export interface ReleaseSbomResult {
  release: ProductReleaseId;
  published?: PublishedSbom | null;
  failure?: SbomPublishFailure | null;
}

export type ReleaseState = {
  type: "no_finished_build";
} | {
  type: "build_removed";
} | {
  no_worker: boolean;
  type: "waiting";
} | {
  done: number;
  total: number;
  type: "reading";
} | {
  message: string;
  failure: ReleaseReadFailure;
  type: "failed";
} | {
  open_questions: number;
  open_questions_can_change: boolean;
  has_unread_lock_files?: boolean;
  all_packages_known: boolean;
  type: "ready";
};

export interface ReleaseSummary {
  id: ProductReleaseId;
  product: ProductId;
  version?: string | null;
  evaluation?: EvaluationId | null;
  packages: string[];
  reading_newer_build: boolean;
  failed_newest_commit?: UnreadableBuild | null;
  commit?: string | null;
  git_ref?: string | null;
  git_tag_name?: string | null;
  state: ReleaseState;
  published?: NewestPublishedDocument | null;
  changed_since_published: boolean;
  unlisted_reason?: string | null;
  created_by?: string | null;
  created_by_key?: string | null;
  uses_older_tag_build: boolean;
}

export interface ReleaseVersion {
  id: ProductReleaseId;
  version?: string | null;
}

export type ReleasedSbomId = string;

export interface RemoveMemberRequest {
  user: string;
}

export interface RemoveTeamMemberRequest {
  user: string;
}

export interface ReportGap {
  worker_elapsed_ms?: number | null;
  worker_tail_ms?: number | null;
  transit_ms?: number | null;
}

export interface RepositoryAccessCheckRequest {
  repository: string;
}

export interface RepositoryFetchStatus {
  checked_at: string;
  ok_at?: string | null;
  failed: boolean;
  error?: string | null;
}

export interface RepositoryFit {
  fits: boolean;
  can_be_selected: boolean;
  reason?: string | null;
  linked_account_can_grant?: boolean;
  missing_allowed_host?: string | null;
}

export interface RepositoryGrantResponse {
  id: GitHostConnectionRepositoryGrantId;
  project: ProjectId;
  project_name?: string | null;
  repository_owner: string;
  repository_name?: string | null;
  source: RepositoryGrantSource;
  created_by?: UserId | null;
  created_at: string;
}

export type RepositoryGrantSource = "admin" | "upgrade" | "state_file" | "write_access" | "auto_add_project";

export interface RepositoryTask {
  name: string;
  display_name: string;
  active: boolean;
}

export type RequestKind = "project" | "cache";

export interface ResetPasswordRequest {
  token: string;
  new_password: string;
}

export type ResourceKind = "api_key" | "ssh_key" | "worker" | "team_worker";

export interface RetiredPublicKeyEntry {
  public_key: string;
  created_at: string;
  retired_at: string;
}

export interface RevokeInvitationRequest {
  user: string;
}

export interface RevokedUserAccessCounts {
  projects: number;
  caches: number;
  teams: number;
  invitations: number;
  sessions: number;
  keys: number;
  superuser: boolean;
}

export type RoleId = string;

export interface RoleListResponse_CacheRoleOwner {
  roles: RoleResponse_CacheRoleOwner[];
  available_permissions: PermissionEntry[];
}

export interface RoleListResponse_ProjectRoleOwner {
  roles: RoleResponse_ProjectRoleOwner[];
  available_permissions: PermissionEntry[];
}

export type RoleResponse_CacheRoleOwner = {
  cache?: CacheId | null;
} & {
  id: RoleId;
  name: string;
  builtin: boolean;
  managed: boolean;
  permissions: string[];
};

export type RoleResponse_ProjectRoleOwner = {
  project?: ProjectId | null;
} & {
  id: RoleId;
  name: string;
  builtin: boolean;
  managed: boolean;
  permissions: string[];
};

export interface RotatedSecret {
  secret: string;
}

export interface RuleContribution {
  rule: string;
  avg: number;
  min: number;
  max: number;
}

export interface RuleDescription {
  rule: string;
  description: string;
}

export interface RunOptions {
  interactive?: boolean;
  cpus?: number | null;
  memory_mb?: number | null;
  network?: boolean | null;
  labels?: string[] | null;
  timeout_secs?: number | null;
  ports?: number[];
}

export interface SampleFileForm {
  file: string;
  settings?: string | null;
  program?: string | null;
}

export interface SaveAnswersResponse {
  answer_group_id: string;
  sbom: ChangedSbomPage;
}

export interface SaveGitHttpsCredentialRequestBody {
  host: string;
  username: string;
  password: string;
}

export interface SaveHostKeyRequestBody {
  host: string;
  port: number;
  public_key: string;
}

export interface SbomComparisonReply {
  compared_with?: ComparedSbom | null;
  changes?: PublishedSbomChanges | null;
}

export type SbomFormat = "cyclonedx" | "spdx";

export interface SbomPackageDetails {
  id: string;
  name: PackageValueWithSource;
  version?: PackageValueWithSource | null;
  license?: PackageValueWithSource | null;
  declared_license?: string | null;
  creator?: CreatorWithSource | null;
  purl?: string | null;
  cpe?: string | null;
  source_url?: string | null;
  registry_page?: RegistryPage | null;
  store_paths: string[];
  files: PackageFile[];
  file_count: number;
  path_from_product: string[];
  depends_on: string[];
  unknown_dependency_reason?: UnknownDependencyReason | null;
  delivered: boolean;
  license_files: PackageLicenseFile[];
  answers: HistoryAnswer[];
  release_scope: AnswerScope;
}

export interface SbomPreview {
  product_name?: string | null;
  product_version?: string | null;
  package_count: number;
}

export interface SbomPreviewForm {
  file: string;
}

export interface SbomPublishFailure {
  code: string;
  message: string;
}

export interface ScannedHostKey {
  public_key: string;
  fingerprint: string;
}

export interface ScimErrorBody {
  schemas: string[];
  status: string;
  scimType?: string | null;
  detail: string;
}

export interface ScoreBucket {
  lo: number;
  hi: number;
  count: number;
}

export interface ScoringSummary {
  sample_size: number;
  score_min: number;
  score_max: number;
  score_avg: number;
  histogram: ScoreBucket[];
  rules: RuleContribution[];
}

export interface SearchHit {
  kind: HitKind;
  label: string;
  sublabel: string;
  route: string;
  starred: boolean;
}

export interface SeenRelease {
  release: ProductReleaseId;
  evaluation?: EvaluationId | null;
  change_key?: string | null;
}

export interface SeenVersionRequest {
  version: string;
}

export interface SeriesPoint {
  bucket_start: string;
  count: number;
  sum: number;
}

export interface ServerConfig {
  version: string;
  commit?: string | null;
  oidc_enabled: boolean;
  login_providers: LoginProviderInfo[];
  password_login_enabled: boolean;
  registration_enabled: boolean;
  email_verification_enabled: boolean;
  smtp_enabled: boolean;
  quic: boolean;
  create_project: CreatePermission;
  create_team: CreatePermission;
  create_cache: CreatePermission;
  github_app_enabled: boolean;
  github_app_page_url?: string | null;
  github_app_install_url?: string | null;
  gitea_oauth_app?: GiteaOAuthAppConfig | null;
  ssh_enabled: boolean;
  ssh_port?: number | null;
  gradient_ci_enabled: boolean;
  gradient_ci_url: string;
  serve_url: string;
  logo_url?: string | null;
  exec_enabled: boolean;
  public_listing: boolean;
  max_keep_evaluations_per_task?: number | null;
  max_cached_nar_storage_gb?: number | null;
  min_poll_interval_secs: number;
}

export type ServerOptionValueSource = "flag" | "env" | "default" | "unset";

export type SessionId = string;

export interface SessionInfo {
  id: string;
  user_agent?: string | null;
  ip?: string | null;
  created_at: string;
  last_used_at: string;
  expires_at: string;
  remember_me: boolean;
  current: boolean;
  is_cli_device_sign_in_session: boolean;
}

export interface SetAttributeRuleRequest {
  attribute_build_learning: AttributeBuildLearningId;
  path: string;
  rule: PathChangeRule;
}

export interface SetDrainingRequest {
  enabled: boolean;
}

export interface SkippedTask {
  task_id: TaskId;
  task_name: string;
  project: string;
  reason: TaskEvaluationNotStartedReason;
  reason_text: string;
}

export interface SopsRecipientResponse {
  age?: string | null;
  ssh: string;
}

export interface SourceFinalize {
  target?: string | null;
  system?: string | null;
  input_overrides?: InputOverrideBody[];
  run?: RunOptions | null;
  source?: BaseCommitRequest | null;
}

export interface SourceUploadForm {
  nar: string;
  target?: string | null;
}

export type SshKeyId = string;

export interface SshKeyInfo {
  id: SshKeyId;
  name: string;
  fingerprint: string;
  created_at: string;
  last_used_at?: string | null;
}

export interface StarredNames {
  projects: string[];
  tasks: StarredTask[];
  caches: string[];
}

export interface StarredTask {
  project: string;
  task: string;
}

export interface StartDeepGcResponse {
  task_id: AdminTaskId;
  status: string;
}

export interface StartedByKey {
  kind: EvaluationStartKeyKind;
  name: string;
}

export interface StartedEvaluationView {
  evaluation: EvaluationId;
  task: string;
  status: EvaluationStatus;
  created_at: string;
}

export interface StorageMetricPoint {
  time: string;
  packages: number;
  bytes: number;
}

export interface StoredNar {
  store_path: string;
  created: boolean;
  signed: boolean;
}

export interface SubscribableCache {
  name: string;
  display_name: string;
  owner_team?: string | null;
  owner_team_display_name?: string | null;
  public: boolean;
  needs_approval: boolean;
  approvers: string[];
}

export interface SubscribeCacheRequest {
  mode?: CacheSubscriptionMode | null;
}

export interface SubscriptionRequestItem {
  cache: string;
  cache_display_name: string;
  project: string;
  project_display_name: string;
  mode: CacheSubscriptionMode;
  requested_by: string;
  requested_by_display_name?: string | null;
  created_at: string;
}

export type SubscriptionStatus = "active" | "pending";

export interface SuggestedAnswer {
  value: string;
  found_in: string;
  confidence?: number | null;
  invalid_spdx_expression: boolean;
}

export interface SupervisedLoop {
  name: string;
  restarts: number;
  pass_errors: number;
  pass_timeouts: number;
  last_ok_seconds_ago?: number | null;
  last_error?: string | null;
}

export interface SupplierSbomForm {
  file: string;
  package: string;
  question: string;
  evaluation?: EvaluationId | null;
  change_key?: string | null;
  reason?: string | null;
}

export interface SyncOutcome {
  commit_hash: string;
  created_tasks: string[];
  updated_tasks: string[];
  deactivated_tasks: string[];
}

export interface TagBuildsResponse {
  builds_tags: boolean;
  receives_git_host_events: boolean;
  initial_branch?: string | null;
}

export interface TagEvaluation {
  tag: string;
  evaluation: EvaluationId;
}

export type TaskActionDeliveryId = string;

export type TaskActionId = string;

export interface TaskChannelResponse {
  url: string;
  channel_branch: string;
  current_update?: ChannelUpdate | null;
  latest_evaluation?: ChannelBranchEvaluation | null;
  history: ChannelUpdate[];
  last_failure?: ChannelUpdatePublishFailure | null;
}

export interface TaskChannelSummary {
  name: string;
  display_name: string;
  channel_branch: string;
  url: string;
  current_update?: ChannelUpdate | null;
  latest_evaluation?: ChannelBranchEvaluation | null;
}

export interface TaskCommitStatusPostAttempt {
  id: TaskCommitStatusPostAttemptId;
  event: string;
  success: boolean;
  response_status?: number | null;
  error_message?: string | null;
  delivered_at: string;
  can_resend?: boolean;
}

export type TaskCommitStatusPostAttemptId = string;

export interface TaskCommitUpdateResponse {
  commit: string;
  update: ChannelUpdateId;
  advanced_at: string;
}

export interface TaskDetailsResponse {
  id: TaskId;
  name: string;
  display_name: string;
  description: string;
  repository: string;
  wildcard: string;
  active: boolean;
  created_at: string;
  keep_evaluations: number;
  last_check_at?: string | null;
  repository_fetch?: RepositoryFetchStatus | null;
  branches: (string | null)[];
  next_polling_trigger_check_at?: string | null;
  queue: QueueSummary;
  last_evaluations: EvaluationSummary[];
  can_edit: boolean;
  can_trigger: boolean;
  permissions: Permission[];
  managed: boolean;
  source_repository: ProjectGitRepositoryId | null;
  kind: TaskKind;
  channel_branch: string | null;
}

export type TaskEvaluationNotStartedReason = "same_commit" | "filter" | "pull_request_action_not_in_trigger" | "no_changed_file_matches_path_filter" | "tag_not_found" | "concurrency" | "commit_message" | "error" | "input_update_running" | "input_update_not_configured" | "fork_pull_request_commit_waits_for_maintainer_approval" | "commit_is_not_current_head" | "no_active_account_can_start";

export interface TaskGitHostChain {
  repository: TaskGitHostChainStep;
  connection: TaskGitHostChainStep;
  incoming_events: TaskGitHostChainStep;
  commit_status: TaskGitHostChainStep;
}

export interface TaskGitHostChainStep {
  state: TaskGitHostChainStepState;
  detail: string;
  at?: string | null;
  action?: TaskGitHostChainStepAction | null;
}

export type TaskGitHostChainStepAction = {
  type: "edit_repository_url";
} | {
  type: "select_connection";
} | {
  git_host_type?: string | null;
  base_url: string;
  type: "create_connection";
} | {
  account: string;
  type: "install_github_app";
} | {
  connection: GitHostConnectionId;
  host: string;
  type: "add_allowed_repository_host";
} | {
  type: "install_webhook";
} | {
  webhook_url: string;
  type: "add_webhook_on_host";
} | {
  type: "change_webhook_secret";
} | {
  task_count: number;
  type: "open_connection_shared_by_tasks";
} | {
  trigger_type: TriggerType;
  type: "add_trigger";
} | {
  type: "turn_on_report_status";
} | {
  type: "test_status_report";
};

export type TaskGitHostChainStepState = "ok" | "attention" | "failing" | "off";

export type TaskId = string;

export type TaskKind = "build_only" | "build_and_publish_channel";

export interface TaskMetricPoint {
  evaluation_id: EvaluationId;
  created_at: string;
  build_time_total_ms: number;
  eval_time_ms?: number | null;
  output_size_bytes?: number | null;
  closure_size_bytes?: number | null;
  runtime_closure_size_bytes?: number | null;
  dependencies_count: number;
}

export interface TaskMetricsResponse {
  keep_evaluations: number;
  points: TaskMetricPoint[];
}

export interface TaskProductsResponse {
  building_tags: TagEvaluation[];
  products: ProductResponse[];
}

export interface TaskRepositoryConnectionAndCommitStatusPatchRequest {
  git_host_connection?: GitHostConnectionId | null;
  report_status?: boolean;
}

export type TaskRepositoryFetchStatus = "verified" | "unchecked" | "failing";

export interface TaskRepositoryResponse {
  repository: string;
  uses_ssh: boolean;
  deploy_key?: string | null;
  fetch?: RepositoryFetchStatus | null;
  git_host_connection?: GitHostConnectionSummary | null;
  report_status: boolean;
  chain: TaskGitHostChain;
  recent_deliveries?: IncomingWebhookDeliveryResponse[];
  status_posts: TaskCommitStatusPostAttempt[];
  available_connections: GitHostConnectionSummary[];
  can_edit: boolean;
  can_manage_integrations: boolean;
  can_create_connection?: boolean;
}

export interface TaskResponse {
  id: TaskId;
  project: ProjectId;
  name: string;
  active: boolean;
  display_name: string;
  description: string;
  repository: string;
  wildcard: string;
  last_evaluation?: EvaluationId | null;
  last_evaluation_status?: EvaluationStatus | null;
  recent_evaluations: HistoryBar[];
  force_evaluation: boolean;
  created_by?: UserId | null;
  created_at: string;
  managed: boolean;
  source_repository: ProjectGitRepositoryId | null;
  keep_evaluations: number;
  concurrency: ConcurrencyPolicy;
  wait_for_workers: boolean;
  retry_failed_builds: boolean;
  sign_outputs: boolean;
  multi_node_evaluation: boolean;
  exec_enabled: boolean;
  only_evaluate: boolean;
  restrict_evaluation_fetches: boolean;
  extra_allowed_uri_prefixes: string[];
  auto_learn_wildcards: string[];
  enable_compile_cache: boolean;
  skip_path_rules: ConfiguredPathRule[];
  repository_fetch?: RepositoryFetchStatus | null;
  branches: (string | null)[];
  next_polling_trigger_check_at?: string | null;
  can_edit: boolean;
  can_trigger: boolean;
  permissions: Permission[];
  kind: TaskKind;
  channel_branch: string | null;
}

export interface TaskRow {
  project: string;
  project_display_name: string;
  task: string;
  task_display_name: string;
  starred: boolean;
  active: boolean;
  tier: Tier;
  latest?: Latest | null;
  latest_evaluation_build_counts?: BuildStatusCounts | null;
  delta?: number | null;
  speed_ms?: number | null;
  history: HistoryBar[];
}

export interface TaskStoredBytes {
  id: TaskId;
  name: string;
  display_name: string;
  project: BoardProject;
  keep_evaluations: number;
  evaluations: number;
  oldest_evaluation_at?: string | null;
  packages: number;
  bytes: number;
}

export type TaskTriggerId = string;

export interface TasksPage {
  filter: Filter;
  counts: Counts;
  total: number;
  tasks: TaskRow[];
}

export interface TeamCacheGrant {
  cache: string;
  display_name: string;
  role?: string | null;
}

export interface TeamDemand {
  builds: UnmetRequirement[];
  network: number;
  secrets: number;
  eval: number;
  exec?: number;
}

export interface TeamGrantEntry {
  team: string;
  display_name: string;
  role?: string | null;
  users: boolean;
  workers: boolean;
  pending: boolean;
}

export interface TeamGrantPickerRow {
  name: string;
  display_name: string;
  member_count: number;
  worker_count: number;
  caller_is_admin: boolean;
}

export type TeamGrantRequestInboxEntry = TeamRequestItem & {
  team: string;
  team_display_name: string;
};

export interface TeamGrants {
  projects: TeamProjectGrant[];
  caches: TeamCacheGrant[];
}

export type TeamId = string;

export interface TeamMemberItem {
  user: string;
  name: string;
  role: TeamRole;
  source: TeamMemberSource;
}

export interface TeamMemberRequest {
  user: string;
  role: TeamRole;
}

export type TeamMemberSource = "api" | "state" | "group" | "sign_in_group";

export interface TeamNameAndDisplayName {
  name: string;
  display_name: string;
}

export interface TeamProjectGrant {
  project: string;
  display_name: string;
  role?: string | null;
  users: boolean;
  workers: boolean;
}

export interface TeamReadinessEntry {
  name: string;
  display_name: string;
  workers: number;
}

export interface TeamRequestItem {
  id: string;
  kind: RequestKind;
  target: string;
  display_name: string;
  role?: string | null;
  users: boolean;
  workers: boolean;
  requested_by?: string | null;
  created_at: string;
}

export interface TeamResponse {
  id: TeamId;
  name: string;
  display_name: string;
  managed: boolean;
  role?: TeamRole | null;
  oidc_group?: string | null;
  scim_group?: string | null;
  new_project_users: boolean;
  new_project_workers: boolean;
  new_project_role?: string | null;
}

export type TeamRole = "admin" | "member";

export interface TeamSummary {
  name: string;
  display_name: string;
  role: TeamRole;
}

export type TeamWorkerEntry = WorkerConnection & {
  worker_id: string;
  display_name: string;
  registered_at: string;
  active: boolean;
  managed: boolean;
  url?: string | null;
  gradient_ci: boolean;
  enable_network: boolean;
  enable_secrets: boolean;
  enable_exec: boolean;
  enable_eval: boolean;
  enable_build: boolean;
  can_manage_workers: boolean;
  max_added_workers: number;
  live?: WorkerLiveInfo | null;
  requested_by_admin: boolean;
  via?: ProxyWorker | null;
};

export interface TextLockReadSettings {
  separator: ColumnDelimiter;
  columns: LockColumnMeaning[];
  comment_prefixes?: string[];
  dependency_line_prefix?: string | null;
  ecosystem?: string | null;
  without_versions?: boolean;
}

export type Tier = "starred_active" | "active" | "starred" | "team" | "member";

export interface TopProjectBuildTime {
  project: string;
  project_name: string;
  project_display_name: string;
  total_build_ms: number;
  build_count: number;
}

export type TrafficKind = "total" | "external";

export interface TransferOwnershipRequest {
  project: string;
}

export interface TransferSkipped {
  conflicting_license_ids: string[];
  reader_conflict_patterns: string[];
  missing_file_patterns: string[];
  conflicting_package_names?: string[];
}

export type TriggerConfig = ChangedFilePathFilter & {
  interval_secs: number;
  branch?: string | null;
} & {
  type: "polling";
} | ChangedFilePathFilter & {
  branches?: string[];
  tags?: string[];
  releases_only?: boolean;
  include_flake_inputs?: boolean;
} & {
  type: "reporter_push";
} | ChangedFilePathFilter & {
  branches?: string[];
  actions?: string[];
  require_approval?: boolean;
} & {
  type: "reporter_pull_request";
} | {
  cron: string;
  branch?: string | null;
  type: "time";
} | ChangedFilePathFilter & {
  branch?: string | null;
} & {
  type: "post_request";
} | {
  interval_secs: number;
  branch?: string | null;
  type: "nix_channel_polling";
} | {
  word: string;
  branches?: string[];
  type: "reporter_pull_request_comment";
};

export interface TriggerFiringQueuedResponse {
  trigger: TaskTriggerId;
}

export interface TriggerOut {
  id: TaskTriggerId;
  task: TaskId;
  type: TriggerType;
  config: unknown;
  active: boolean;
  is_default: boolean;
  last_fired_at?: string | null;
  created_at: string;
  updated_at: string;
  has_secret: boolean;
  post_request_url?: string | null;
  generated_secret?: string | null;
}

export type TriggerType = "polling" | "reporter_push" | "reporter_pull_request" | "time" | "post_request" | "nix_channel_polling" | "reporter_pull_request_comment";

export interface UndoAnswersRequest {
  evaluation: EvaluationId | null;
  change_key?: string | null;
}

export type UnknownDependencyReason = {
  type: "not_delivered";
} | {
  type: "store_path_not_assigned_or_cached";
} | {
  path: string;
  type: "missing_dependencies";
} | {
  type: "uploaded_sbom";
} | {
  type: "typed_in_form";
} | {
  type: "source_without_dependency_info";
};

export interface UnlistedReasonRequest {
  reason?: string | null;
}

export interface UnmetRequirement {
  architecture: string;
  required_features: string[];
  build_count: number;
}

export interface UnreadableBuild {
  commit: string;
  failure: ReleaseReadFailure;
  message: string;
}

export interface UpdateActionRequest {
  name?: string | null;
  config?: ActionConfig | null;
  events?: string[] | null;
  active?: boolean | null;
}

export interface UpdateAllWorkersRequest {
  draining: boolean;
}

export interface UpdateCacheSubscriptionRequest {
  sign_outputs?: boolean | null;
}

export interface UpdateFlakeInputOverrideRequest {
  input_name?: string | null;
  url?: string | null;
}

export interface UpdateTriggerRequest {
  config?: TriggerConfig | null;
  active?: boolean | null;
}

export interface UpdateWebhookRequest {
  name?: string | null;
  url?: string | null;
  events?: string[] | null;
  active?: boolean | null;
}

export interface UpdateWorkerRequest {
  draining?: boolean | null;
}

export type UploadSessionId = string;

export interface UpstreamCacheItem {
  id: CacheUpstreamId;
  display_name: string;
  mode: CacheSubscriptionMode;
  upstream_cache_id?: CacheId | null;
  upstream_cache_name?: string | null;
  url?: string | null;
  public_key?: string | null;
  kind: string;
  remote_cache?: string | null;
  http1_only: boolean;
  never_copy_to_cache: boolean;
  active: boolean;
  stored_url_has_user_password_or_query: boolean;
  credential_scheme?: CredentialSchemeItem | null;
}

export type UpstreamTestResponse = {
  ok: boolean;
  http1: ProtocolProbe;
  http2: ProtocolProbe;
  message: string;
  kind: "http";
} | {
  ok: boolean;
  websocket_handshake: ProtocolProbe;
  message: string;
  kind: "gradient_proto";
};

export interface UrlRequest {
  project: string;
  url: string;
  ref?: string | null;
  rev?: string | null;
  target?: string | null;
  input_overrides?: InputOverrideBody[];
}

export interface UserAccessSummary {
  active?: boolean;
  superuser: boolean;
  projects: UserAccessibleProjectOrCacheRow[];
  caches: UserAccessibleProjectOrCacheRow[];
  teams: UserTeamMembership[];
}

export interface UserAccessibleProjectOrCacheRow {
  name: string;
  display_name: string;
  owner_team?: TeamNameAndDisplayName | null;
  role?: string | null;
  reasons: PersonAccessReason[];
}

export type UserId = string;

export interface UserInfoResponse {
  id: string;
  username: string;
  name: string;
  email: string;
  email_verified?: boolean;
  superuser: boolean;
  last_seen_version?: string | null;
  can_create_cache: boolean;
}

export interface UserRequest {
  userName: string;
  externalId?: string | null;
  name?: NameRequest | null;
  displayName?: string | null;
  emails?: EmailResource[];
  active?: boolean;
}

export interface UserResource {
  schemas: string[];
  id: string;
  userName: string;
  externalId?: string | null;
  name: NameResource;
  displayName: string;
  emails: EmailResource[];
  active: boolean;
  meta: Meta;
}

export interface UserSearchResult {
  id: string;
  username: string;
  name: string;
}

export interface UserTeamMembership {
  name: string;
  display_name: string;
  role: TeamRole;
  source: TeamMemberSource;
}

export type Value = unknown;

export type ValueChange = "added" | "removed" | "changed";

export type ValueOrigin = {
  user?: string | null;
  reason?: string | null;
  type: "answer";
} | {
  path: string;
  type: "manifest";
} | {
  path: string;
  type: "lock_file";
} | {
  type: "nixpkgs";
} | {
  type: "derivation";
} | {
  type: "source_url";
} | {
  type: "uploaded_sbom";
} | {
  type: "product_settings";
} | {
  type: "first_stored_date";
} | {
  type: "gradient_knowledge";
} | {
  type: "task_repository_commit";
};

export type VerifyGate = "none" | "eval" | "build";

export interface VisibleWorkerBuildSlotCounts {
  used_build_slot_count: number;
  total_build_slots: number;
}

export type WaitingReason = {
  unmet: UnmetRequirement[];
  connected_workers: number;
  available_architectures: string[];
  kind: "workers";
} | {
  capability: EvalCapability;
  connected_workers: number;
  kind: "eval_workers";
} | {
  kind: "no_cache";
} | {
  kind: "cache_storage_full";
} | {
  kind: "draining";
} | {
  pending_shared_builds: number;
  kind: "graph_stuck";
} | {
  pending_shared_builds: number;
  failing_upstream_caches: string[];
  kind: "upstream_caches";
} | {
  unmet: ExecUnmet;
  connected_workers: number;
  matching_workers: number;
  kind: "exec_workers";
} | {
  kind: "manual_start";
} | {
  waiting_exec_jobs: number;
  kind: "exec_jobs";
} | {
  builds_waiting_for_memory: number;
  needed_free_memory_mb: number;
  kind: "more_memory_workers";
};

export type WalkMode = "pruned" | "full";

export type WebhookDeliveryId = string;

export type WebhookId = string;

export interface WebhookNewestDeliveryAttemptSummary {
  success: boolean;
  delivered_at: string;
  response_status?: number | null;
  error_message?: string | null;
}

export interface WebhookResponse {
  id: WebhookId;
  scope: WebhookScope;
  name: string;
  url: string;
  events: string[];
  active: boolean;
  last_fired_at?: string | null;
  last_delivery?: WebhookNewestDeliveryAttemptSummary | null;
  created_by?: UserId | null;
  created_at: string;
  updated_at: string;
}

export type WebhookScope = "project" | "cache" | "instance" | "team";

export interface WorkerConnection {
  connected: boolean;
  last_error?: ConnectionFailure | null;
}

export interface WorkerConnectionEntry {
  connected_at: string;
  disconnected_at?: string | null;
}

export interface WorkerInfo {
  id: string;
  capabilities: GradientCapabilities;
  architectures: string[];
  system_features: string[];
  max_concurrent_builds: number;
  assigned_job_count: number;
  draining: boolean;
  authorized_peers?: ProjectId[] | null;
  exec?: ExecOffer | null;
}

export interface WorkerLiveInfo {
  capabilities: GradientCapabilities;
  architectures: string[];
  system_features: string[];
  max_concurrent_builds: number;
  assigned_job_count: number;
  draining: boolean;
  ram_total_mb?: number | null;
}

export interface WorkerLoad {
  by_capability: LoadBucket[];
  by_architecture: LoadBucket[];
  by_feature: LoadBucket[];
}

export interface WorkerLoadAverage {
  by_capability: AverageLoadBucket[];
  by_architecture: AverageLoadBucket[];
}

export interface WorkerMetricsResponse {
  worker_id: string;
  display_name: string;
  samples: WorkerSamplePoint[];
  connections: WorkerConnectionEntry[];
  jobs_dispatched: number;
}

export interface WorkerNet {
  worker_id?: string | null;
  worker_name?: string | null;
  upload_speed_mbps?: number | null;
  download_speed_mbps?: number | null;
  disk_speed_mbps?: number | null;
}

export interface WorkerOwningTeam {
  id: TeamId;
  name: string;
  display_name: string;
  active: boolean;
  managed: boolean;
}

export interface WorkerProjectRegistration {
  project: BoardProject;
  display_name: string;
  active: boolean;
  managed: boolean;
}

export interface WorkerRegistrationResponse {
  id: string;
  name: string;
  url: string;
  peer_id: string;
  token: string;
  nixos_configuration: string;
}

export interface WorkerSamplePoint {
  at: string;
  cpu_usage_pct?: number | null;
  ram_free_mb?: number | null;
  ram_total_mb?: number | null;
  disk_speed_mbps?: number | null;
  upload_speed_mbps?: number | null;
  download_speed_mbps?: number | null;
  assigned_jobs: number;
  max_concurrent_builds: number;
  state: number;
}

export interface WorkerTestResponse {
  ok: boolean;
  connected: boolean;
  authorized_for_project: boolean;
  message: string;
}

export interface WorkerTotals {
  machine_time_ms?: number;
  full_load_time_ms?: number;
  hardest_working?: HardestWorkingWorkerMachineTime | null;
  since?: string | null;
}

export interface YearlyBinaryCacheTotals {
  nars_served?: number;
  bytes_served?: number;
  builds_substituted?: number;
}

export type YearlyBuildRecordMetric = "build_time" | "peak_ram" | "cpu_time";

export interface YearlyEvaluationBuildTimeAndExecJobTotals {
  evaluations?: number;
  builds?: number;
  build_time_ms?: number;
  exec_jobs?: number;
  exec_jobs_since?: string | null;
}

export interface YearlyRecapResponse {
  year: number;
  created_at: string;
  data_since: string;
  opened: boolean;
  statistics: YearlyRecapStatistics;
}

export interface YearlyRecapStatistics {
  totals?: YearlyEvaluationBuildTimeAndExecJobTotals;
  most_built_project?: MostBuiltProject | null;
  busiest_task?: BusiestTask | null;
  records?: RecapBuildRecord[];
  cache?: YearlyBinaryCacheTotals;
  busiest_build_day?: BusiestDay | null;
  busiest_evaluation_day?: BusiestDay | null;
  workers?: WorkerTotals;
}
