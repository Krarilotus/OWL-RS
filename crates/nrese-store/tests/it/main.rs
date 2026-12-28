//! The integration tests of `nrese-store`, as one binary: one link instead of one per
//! file. Each file is a module; `support` holds what they share.
#![allow(clippy::disallowed_methods)] // the tests' own texts

mod support;
#[path = "../../examples/perf_lab/support_family.rs"]
mod support_family;

mod backup_restore_tests;
mod bulk_load_tests;
mod catalog_ontology_store_tests;
mod certificate_read_tests;
mod closure_status_tests;
mod convert_tests;
mod datatype_clash_tests;
mod disjoint_values_tests;
mod dl;
mod dl_oracle_tests;
mod document_end_tests;
mod empty_list_tests;
mod entailment_tests;
mod equality_compact_tests;
mod equality_pending_tests;
mod equality_rule_names_tests;
mod explanation_refusal_tests;
mod explanation_tests;
#[cfg(target_os = "linux")]
mod full_volume_tests;
mod graph_alias_input_tests;
mod header_properties_tests;
mod hidden_union_writes;
mod ill_typed_literal_status_tests;
mod image_backup_tests;
mod implicit_prefix_tests;
mod inferred_access_tests;
mod kept_status_tests;
mod language_datatype_tests;
mod language_string_conversion_tests;
mod literal_equality_status_tests;
mod mutation_pipeline_tests;
mod mutation_safety_tests;
mod no_step_status_tests;
mod old_file_tests;
mod open_settles_tests;
mod ql_assertion_tests;
mod ql_consistency_cases_tests;
mod ql_consistency_setting_tests;
mod ql_consistency_tests;
mod ql_load_order_tests;
mod ql_pattern_tests;
mod ql_probe_warmth_tests;
mod ql_rewriting_tests;
// The schema reads' work counters it reads are in debug builds only.
#[cfg(debug_assertions)]
mod ql_schema_reuse_tests;
mod ql_scope_member_tests;
mod ql_scope_reader_tests;
mod ql_top_property_tests;
mod ql_universal_role_tests;
mod quarantine_tests;
mod query_cache_tests;
mod query_execution_tests;
mod rdf12_tests;
mod rdf12_version_tests;
mod readable_graphs_tests;
mod reasoner_ttl_fixture_tests;
mod replica_fail_closed_tests;
mod replica_local_write_tests;
mod repository_catalog_tests;
mod restore_interrupt_tests;
mod restore_time_cutoff_tests;
mod restricted_evidence_tests;
mod rule_names_tests;
mod scope_tests;
mod search_scope_tests;
mod session_schedule_tests;
mod shacl_equality_tests;
mod shacl_gate_tests;
mod shacl_request_shapes_tests;
mod speculative_tests;
mod store_format_tests;
mod store_reopen_tests;
mod store_role_table_tests;
mod store_role_tests;
mod store_service_tests;
mod support_cap_tests;
mod support_round_tests;
mod transfer_memory_tests;
mod triple_depth_ceiling_tests;
mod triple_depth_tests;
mod unkept_facts_tests;
mod unread_import_status_tests;
mod update_memory_tests;
mod upload_rejection_tests;
mod upload_staging_tests;
mod upload_tests;
mod user_rules_tests;
mod write_path_tests;
