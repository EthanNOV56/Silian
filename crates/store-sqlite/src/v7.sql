-- P7 schema extension (v6 -> v7): additive call audits, restricted review reasons, and anchored history checkpoints.
create table call_audits(
  call_id text primary key,
  turn text not null,
  attempt integer not null,
  role text not null,
  provider_id text not null,
  model text not null,
  input_watermark integer not null,
  started_at integer not null,
  finished_at integer not null,
  outcome_kind text not null,
  request_id text,
  http_status integer,
  prompt_tokens integer,
  completion_tokens integer,
  total_tokens integer,
  dropped_rounds integer not null default 0,
  summarized_rounds integer not null default 0,
  estimated_input_tokens integer not null default 0,
  draft_id text,
  has_reason integer not null default 0,
  config_summary_json text not null
);
create index call_audits_turn on call_audits(turn, attempt, started_at);

create table review_reasons(
  call_id text primary key,
  turn text not null,
  conversation text not null,
  reason text,
  created_at integer not null
);
create index review_reasons_conv on review_reasons(conversation);

create table history_checkpoints(
  source_instance text not null,
  conversation text not null,
  checkpoint_id text not null,
  anchor_message_id text,
  anchor_seq integer,
  status text not null,
  reason text,
  recorded_at integer not null,
  primary key(source_instance, conversation, checkpoint_id)
);
create index history_checkpoints_conv on history_checkpoints(conversation, anchor_seq);

pragma user_version=7;
