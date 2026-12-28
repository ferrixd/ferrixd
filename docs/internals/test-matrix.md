# Cross-feature test matrix

Most tests exercise one feature. Regressions tend to appear where features
meet, for example a multiline message that is redacted on a linked server, or
a plugin's rewrite that has to survive a restart. This page lists the
combinations that matter, how critical each one is, and which tests cover it.
CI checks that every test named here exists (`ci/test-matrix/check.py`, in
the `fmt · clippy · test` job), so a renamed or deleted test can't leave a
row claiming coverage it no longer has.

**Priority** is the damage a regression would do:

- **P1** loses or leaks data, or splits the network.
- **P2** breaks a feature for its users.
- **P3** is cosmetic or has a workaround.

**Coverage** is one of:

- **covered**: a test drives all the features of the row together.
- **partial**: tests cover pairs of the features, not all of them at once.
- **gap**: no test yet. The row says what is missing.

Test references are `<file>::<test>`:

- `integration::…` is `crates/ferrixd/tests/integration.rs`.
- `federation::…` is `crates/ferrixd/tests/federation.rs`.
- `upgrade::…` is `crates/ferrixd/tests/upgrade.rs`.
- `plugin_abi::…` is `crates/ferrixd/tests/plugin_abi.rs`.
- `outbound::…` is `crates/ferrixd/tests/outbound.rs`.
- `webpush_persistence::…` is `crates/ferrixd/tests/webpush_persistence.rs`.
- `state::…`, `persist::…`, `search::…` and the like are the unit tests in `crates/ferrixd/src/<file>.rs`.
- A path is a script that CI runs.

## The matrix

| # | Feature A | Feature B | Feature C | Priority | Coverage | Tests |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | Multiline | Message history | Full-text search | P2 | covered | `integration::search_replays_a_multiline_message_as_one`, `integration::multiline_history_replays_one_message_and_redacts_by_batch_msgid`, `integration::a_history_page_of_multiline_messages_larger_than_the_sendq_is_streamed` |
| 2 | Multiline | Message deletion | Federation | P1 | covered | `integration::multiline_messages_span_linked_servers`, `state::redacting_a_relayed_multiline_message_names_its_lines_too`, `state::a_server_that_received_a_batch_names_its_lines_when_redacting`, `state::a_batch_redacted_while_collected_is_neither_delivered_nor_stored` |
| 3 | Message history | Reconnect | Read markers | P2 | covered | `integration::a_reconnect_resumes_at_the_read_marker_with_the_missed_messages`, `integration::read_marker_is_monotonic_and_replies`, `integration::rejoin_restores_an_accounts_channels` |
| 4 | Federation | Version change | Channel synchronization | P1 | covered | `ci/federation/interop.py`: chains of this build and released binaries, on every push with eight releases and weekly with every minor line ([results](/reference/server-compatibility#ferrixd-releases)) |
| 5 | WASM plugins | Message processing | Persistence | P1 | covered | `integration::persistence_stores_what_the_plugins_let_through_as_they_left_it`, `integration::a_plugin_rewrite_is_cut_to_fit_the_line`, `plugin::observe_only_hooks_never_count_as_blocks` |
| 6 | Web client | Push notifications | Multi-device use | P2 | partial | `integration::webpush_registers_and_pushes_dms_and_mentions_only`, `integration::devices_of_one_account_share_one_user`, `integration::a_batch_reaches_the_sender_s_other_devices_as_each_negotiated`, `webpush_persistence::an_endpoint_belongs_to_the_account_that_registered_it_last`. The web client's own push handling is tested in `web/` (`npm test`). Two tabs of one account in a real browser: `web/e2e/reconnect.spec.ts`. No test delivers a push to a browser. |
| 7 | File uploads | Message history | Message deletion | P2 | partial | `integration::filehost_uploads_over_http`, `integration::redact_deletes_from_history_and_notifies`, `ci/restore/restore.py` (uploads and the messages that link them, restored together). Redacting a message does not delete the file it links to. That is by design (the link is a capability), but no test pins it down. |
| 8 | Backup | Database migration | Restore | P1 | covered | `upgrade::from_1_0_0::opens_with_everything_kept` (and one per reference database), `upgrade::an_interrupted_search_index_migration_is_completed`, `integration::online_backup_restores_accounts_founders_and_guaranteed_messages`, `ci/restore/restore.py`, `ci/upgrade/upgrade.py` |
| 9 | Channel rename | Multiline | Message deletion | P2 | covered | `integration::a_multiline_batch_ends_under_its_channel_s_new_name`, `state::a_redaction_under_the_old_name_cancels_a_batch_collected_across_a_rename`, `state::a_redaction_under_the_old_name_finds_a_batch_committed_before_a_rename` |
| 10 | Search | Message history | Visibility (membership, DMs) | P1 | covered | `integration::search_and_chathistory_share_one_visibility_rule`, `integration::search_finds_visible_messages_only`, `search::a_text_search_returns_the_newest_matches_of_its_scope` |
| 11 | Multi-device | Federation | Direct messages | P2 | covered | `integration::a_dm_to_another_server_reaches_the_sender_s_other_devices`, `integration::direct_calls_to_another_server_bind_to_one_device` |
| 12 | Persistence | Retention | Search index | P2 | covered | `persist::the_writer_keeps_the_archive_within_the_retention_window`, `persist::a_pruned_search_index_is_merged_as_it_goes`, `persist::an_index_an_interrupted_migration_left_empty_is_rebuilt`, `persist::an_index_holding_only_later_messages_is_rebuilt`, `persist::a_migration_stopped_part_way_leaves_no_half_index` |
| 13 | Federation | Netsplit and reconnect | Channel and user state | P1 | covered | `federation::three_servers_agree_through_a_partition_and_a_reconnect`, `federation::conflicting_changes_during_a_split_converge`, `federation::the_older_channel_wins_everywhere`, `federation::nick_collisions_leave_one_holder_everywhere`, `federation::random_partitions_converge_seed_1` (and eight more seeds, on four servers), `link::changes_that_cross_on_a_link_are_settled`, `link::a_channel_dropped_while_somebody_joined_it_comes_back`, `link::the_burst_of_a_channel_whose_members_all_collided_is_void`, `state::every_link_hears_of_the_loser_of_a_collision` |
| 14 | Federation | Channel registration | Netjoin | P2 | covered | `federation::a_registered_channel_s_saved_state_reaches_the_others`, `federation::a_cleared_default_mode_survives_the_burst` |
| 15 | Update check, reporting | Upgraded configuration | Privacy | P1 | covered | `outbound::upgraded_and_example_configurations_report_nothing`, `outbound::nothing_is_sent_while_the_switches_are_off`, `outbound::an_update_check_sends_nothing_about_the_server`, `outbound::a_heartbeat_holds_the_documented_fields_and_nothing_personal` |
| 16 | Update check, reporting | Unreachable service | Client connections | P1 | covered | `outbound::a_failed_update_check_is_only_noted`, `outbound::a_source_that_hangs_holds_up_nothing`, `outbound::failed_reports_back_off_and_recover` |
| 17 | Release archives | Every supported platform | Persistence | P1 | covered | `ci/smoke/smoke.py`, on each release ([which platforms](/guide/installation)) |
| 18 | WASM plugins | Version change | Hooks, actions and queries | P1 | covered | `plugin_abi::plugins_of_every_level_can_veto`, `plugin_abi::actions_work_for_plugins_of_every_level`, `plugin_abi::queries_answer_plugins_of_every_level`, `plugin_abi::the_llm_assistant_of_1_4_0_works` (plugins compiled for earlier levels, never rebuilt), `ci/plugins/plugins.py` (today's examples and the SDK's ten languages in a running server) |
| 19 | Channel modes (`+l`, `+C`, mutes) | Invitations | Federation, TS6 | P1 | covered | `federation::limits_invites_mutes_and_no_ctcp_hold_across_links`, `integration::an_operators_invite_lifts_the_limit_once`, `integration::a_mute_silences_without_keeping_out`, `integration::no_ctcp_lets_only_actions_through`, `ci/federation/interop.py` with solanum |
| 20 | Bans (end, ranges) | Persistence | Federation | P1 | covered | `integration::runtime_bans_survive_a_restart`, `integration::a_ban_exists_once_and_can_end`, `federation::a_lifted_gline_ends_on_linked_servers` |
| 21 | Password reset | Sessions and tokens | Federation | P1 | covered | `integration::a_forgotten_password_is_reset_by_e_mail`, `integration::password_resets_are_limited`, `federation::a_password_reset_ends_sessions_on_other_servers` |
| 22 | PROXY protocol, `X-Forwarded-For` | Bans, limits | WebSocket | P1 | covered | `integration::a_client_behind_a_proxy_has_its_own_address`, `integration::nobody_but_a_proxy_names_an_address`, `integration::a_reverse_proxy_names_websocket_clients` |
| 23 | Host names of clients | Bans, operator hosts | Cloaking | P2 | covered | `integration::bans_and_operator_hosts_may_name_a_host`, `integration::a_cloak_hides_the_host_name` |
| 24 | `SILENCE` | `TAGMSG`, `INVITE`, multiline | Message history, search | P1 | covered | `integration::silence_covers_tagmsg_invite_and_the_history` |
| 25 | WASM plugins | Bots | `KILL` and bans | P2 | covered | `integration::a_plugin_bot_comes_back_after_a_kill_but_not_past_a_ban` |
| 26 | Bot mode | Multiline, message history | Federation, anonymous channels | P2 | covered | `integration::a_multiline_batch_of_a_bot_is_tagged_like_a_single_message`, `integration::a_multiline_batch_of_a_bot_is_tagged_on_linked_servers` |
| 27 | Required account | Registration before connecting, `REHASH` | Services, plugin bots, federation | P1 | covered | `integration::a_required_account_keeps_guests_out`, `integration::an_account_verified_before_connecting_is_enough`, `integration::a_registration_is_answered_while_its_mail_is_still_on_the_way`, `integration::a_mail_that_fails_later_frees_the_name_also_without_its_client`, `integration::a_client_is_told_that_its_code_could_not_be_sent`, `integration::a_client_waits_for_every_code_it_asked_for`, `integration::a_client_cannot_stay_by_asking_for_more_and_more_codes`, `integration::nobody_becomes_a_guest_once_an_account_is_required`, `integration::an_account_of_the_configuration_ends_logins_to_a_registered_one_of_its_name`, `connection::a_registration_does_not_log_in_to_another_account_of_the_name`, `integration::a_login_from_before_an_account_was_taken_out_is_none_to_the_one_that_is_back`, `integration::a_login_does_not_end_up_in_another_account_of_the_same_name`, `integration::a_login_to_an_account_deleted_before_registering_does_not_count`, `connection::race_tests::an_account_that_ends_while_registering_does_not_count`, `connection::race_tests::an_always_on_user_does_not_outlive_the_account_while_detaching`, `connection::race_tests::no_device_joins_a_user_that_is_leaving`, `connection::race_tests::a_logout_does_not_hit_a_login_made_since`, `connection::race_tests::deleting_an_account_spares_its_successor`, `connection::race_tests::a_device_joins_only_a_user_of_the_very_same_account`, `connection::race_tests::a_waiting_command_does_not_run_after_the_refusal`, `connection::race_tests::a_labeled_isupport_list_is_not_the_last_word_if_it_is_out_of_date`, `integration::a_failed_mail_to_a_new_address_leaves_the_account`, `integration::a_failed_mail_is_reported_to_the_device_that_asked`, `integration::requiring_an_account_is_announced_by_rehash_and_spares_the_connected`, `integration::requiring_an_account_is_also_news_while_connecting`, `integration::an_account_taken_out_of_the_configuration_ends_its_logins`, `integration::an_account_that_ends_takes_all_devices_and_always_on_users_along`, `state::tests::a_login_to_a_removed_account_is_not_one_to_its_namesake`, `command::batch_recipient_tests::the_last_word_about_required_accounts_is_the_current_one`, `integration::services_and_plugin_bots_need_no_account`, `integration::users_of_linked_servers_need_no_account_here`. The web client in a real browser: `web/e2e/auth.spec.ts` |
| 28 | Reactions (`TAGMSG`) | `CHATHISTORY` pages and their limit | `draft/event-playback`, `SILENCE` | P1 | covered | `integration::reactions_come_with_their_message_in_the_history`, `integration::a_reaction_in_a_direct_message_follows_its_account_and_ends_with_a_redaction`, `integration::a_silenced_reaction_does_not_come_with_its_message`, `integration::a_search_finds_messages_without_their_reactions`. A reaction taken back meanwhile, also after a nick change: `web/test/history.test.ts` |
| 29 | Encrypted messages | History, search, reactions, `REDACT` | Linked servers, offline accounts, channel mode `+E` | P1 | covered | `integration::encrypted_messages_show_no_text_to_anyone_who_cannot_read_them`, `integration::a_channel_that_requires_encryption_refuses_plaintext`, `integration::an_encrypted_message_waits_for_an_account_that_is_away`, `integration::the_deletion_of_an_encrypted_message_reaches_every_user_of_the_account`, `integration::the_deletion_of_an_encrypted_message_does_not_follow_the_nick`, `integration::the_mailbox_keeps_handshakes_for_devices_that_are_away`, `integration::an_upload_is_answered_under_its_label`, `integration::a_text_that_looks_like_a_stored_ciphertext_stays_as_it_is`, `federation::end_to_end_encryption_spans_the_network`, `federation::an_encrypted_message_waits_wherever_the_account_logs_in`, `state::tests::a_kept_message_of_a_peer_counts_once_and_only_if_it_is_encrypted`, `state::tests::a_kept_message_is_stored_and_passed_on_as_one_step_for_a_redaction`, `state::tests::a_kept_message_reaches_whoever_has_logged_in_since`, `state::tests::a_kept_message_reaches_every_user_of_the_account`, `mailbox::tests::nothing_arrives_for_a_device_that_was_removed_meanwhile`, `state::tests::an_acknowledged_handshake_stays_deleted_in_the_database`; in browsers: `web/e2e/encryption.spec.ts` |
| 30 | `obsidianirc/cmdslist` | Operator classes | Runtime settings, `REHASH`, multiclient | P2 | covered | `integration::a_client_learns_which_commands_it_can_use`, `integration::every_device_learns_about_an_operator_status`, `commands::every_command_of_the_dispatcher_is_listed`. The web client: `web/test/polish.test.ts` |
| 31 | File uploads | `TOKEN` (upload tokens) | Encrypted uploads, accounts | P1 | covered | `integration::obby_uploads_with_a_token_for_uploads_only`, `integration::obby_is_told_that_only_encrypted_uploads_are_taken` |
| 32 | `WHOIS` in batches | Multiclient | Operators, `labeled-response`, linked servers | P1 | covered | `integration::whois_shows_each_connection_in_its_own_batch`, `integration::whois_keeps_the_connections_of_others_private`, `integration::whois_shows_the_profile_of_a_user_on_another_server`. The web client: `web/e2e/people.spec.ts` |
| 33 | Link previews | Message history | Federation, `draft/multiline`, `REDACT` | P1 | covered | `integration::a_link_gets_its_preview_after_the_message`, `integration::previews_are_only_made_where_they_are_wanted`, `integration::a_preview_waits_for_a_deletion`, `integration::a_deleted_message_gets_no_preview`, `integration::clients_cannot_make_previews`, `integration::one_server_of_a_network_makes_the_preview`. No test asks a real site: the pages come from the test |
| 34 | Commands of bots (`draft/bot-cmds`) | client batches, linked servers, history | plugin ABI 6, channel ranks, web client | P1 | covered | `integration::a_plugin_bot_describes_its_commands_and_gets_checked_calls`, `integration::a_long_list_of_commands_arrives_in_one_batch`, `integration::a_batch_of_commands_is_checked`, `integration::questions_for_commands_and_calls_are_not_kept`, `integration::a_call_is_of_who_sent_it_not_of_who_has_the_nick`, `integration::the_id_of_a_sender_is_for_bots_only`. The client's part: `web/test/botcmds.test.ts` and `web/e2e/chat.spec.ts` |
| 35 | Steps of bots (`draft/bot-tools`) | capabilities, client batches, linked servers, history | plugin ABI 6, channel ranks, web client | P1 | covered | `integration::steps_of_bots_reach_only_clients_that_want_them`, `integration::batches_of_steps_stay_together`, `integration::a_batch_of_steps_is_checked`, `integration::a_plugin_s_bot_shows_its_steps_and_obeys_those_who_may`, `integration::who_asks_a_bot_from_a_linked_server_steers_it`, `integration::an_answer_that_is_blocked_ends_the_workflow_too`, `integration::private_steps_go_to_the_same_user_under_another_nick`. The client's part: `web/test/bottools.test.ts` and `web/e2e/chat.spec.ts` |
| 36 | Bots in channels (`obby.world/channel-bots`) | capabilities, client batches, registered channels | plugin ABI 6, channel ranks, configuration, web client | P1 | covered | `integration::a_client_is_told_which_bots_a_channel_has`, `integration::operators_of_a_channel_bring_in_the_bots_released_for_it`, `integration::bots_of_a_registered_channel_come_back_after_a_restart`, `integration::a_bot_kicked_right_before_it_is_killed_stays_out`, `integration::a_bot_is_fetched_only_for_who_still_may`, `integration::a_withdrawn_bot_can_only_be_taken_out`, `integration::who_called_a_bot_is_relayed_as_it_is`, `integration::a_channel_that_is_gone_leaves_no_requests_behind`. The client's part: `web/test/channelbots.test.ts` and `web/e2e/chat.spec.ts` |
| 37 | Named modes (`draft/named-modes`) | `MODE`, capabilities, history, linked servers | channel ranks, secret channels, web client | P2 | covered | `integration::modes_have_names_for_clients_that_ask_for_them`, `integration::names_of_modes_give_no_more_away_than_mode`. The client's part: `web/test/people.test.ts` |
| 38 | Speaking with an account only (`+M`) | Login, voice, bans, multiline | Channel calls, federation, web client | P1 | covered | `integration::an_account_can_be_needed_to_speak`, `integration::who_needs_an_account_to_speak_listens_in_calls`, `federation::an_account_needed_to_speak_holds_across_links`. The client's part: `web/test/people.test.ts`, `web/test/polish.test.ts` and `web/e2e/chat.spec.ts` |
| 39 | No color codes (`+c`) | `NOTICE`, multiline, `STATUSMSG`, encrypted messages | Federation, web client | P2 | covered | `integration::a_channel_can_refuse_colors`, `integration::no_colors_lets_encrypted_messages_through`, `federation::no_colors_hold_across_links`. The client's part: `web/test/people.test.ts` and `web/test/polish.test.ts` |

Rows 1–8 are the initial matrix from
[#148](https://github.com/ferrixd/ferrixd/issues/148). Later rows cover
combinations that have broken before (see below) or that a release changed.

## Regression tests for fixed integration bugs

These bugs crossed feature boundaries. Each one has a test that would fail if
it came back.

| Fixed in | Bug | Test |
| --- | --- | --- |
| 1.4.0 | DM history filed by nick was visible to an account that took the nick | `integration::dm_history_is_filed_by_identity_not_nick`, `upgrade::direct_messages_follow_the_identity_rule` |
| 1.9.1 | A multiline message replayed after a restart as separate lines, and could not be deleted by its batch msgid | `integration::a_multiline_message_survives_a_restart_whole_and_can_be_deleted_after_it` |
| 1.9.1 | A redaction under a channel's old name missed a batch collected across a rename | `state::a_redaction_under_the_old_name_cancels_a_batch_collected_across_a_rename` |
| 1.9.1 | A plugin's rewrite could make a line longer than 512 bytes, live, in multiline and on replay | `integration::a_plugin_rewrite_is_cut_to_fit_the_line` |
| 1.11.0 | An interrupted search-index migration left an incomplete index for good | `persist::an_index_an_interrupted_migration_left_empty_is_rebuilt`, `persist::an_index_holding_only_later_messages_is_rebuilt`, `upgrade::an_interrupted_search_index_migration_is_completed` |
| 1.12.0 | After a netsplit, two halves that had set different topics, keys or limits swapped them instead of agreeing on one | `federation::conflicting_changes_during_a_split_converge` |
| 1.12.0 | The losing side of a channel conflict kept its bans, the winning side did not have them | `federation::the_older_channel_wins_everywhere` |
| 1.12.0 | A channel that had `+n` or `+t` switched off had it on again on servers that linked later | `federation::a_cleared_default_mode_survives_the_burst` |
| 1.12.0 | `WHOIS` and `WHO` showed a remote user's server by its SID, and `WHO` did not mark remote operators | `federation::remote_users_are_shown_with_their_server_s_name` |
| 1.12.0 | A registered channel's saved topic and modes stayed on the server that held the registration | `federation::a_registered_channel_s_saved_state_reaches_the_others` |
| 1.11.0 | A text search on a large archive sorted every match before applying its limit | `search::a_text_search_returns_the_newest_matches_of_its_scope` (result order). The speed is measured in [Benchmarks](/internals/benchmarks#sqlite-archive) |
| 1.16.0 | A person without voice could send reactions and typing notices to a moderated channel | `integration::tagmsg_obeys_the_moderated_mode` |
| 1.16.0 | Another spelling of a nick under `rfc1459` got around a ban | `integration::a_nick_ban_covers_the_rfc1459_spellings` |
| 1.16.0 | An IPv4 client of an IPv6 listener got around bans on IPv4 addresses | `integration::an_ipv4_client_on_a_dual_stack_listener_is_an_ipv4_client` |
| 1.16.0 | An invitation was used up by a `JOIN` that a plugin refused | `integration::an_invite_outlasts_a_join_a_plugin_refused` |
| 1.16.0 | The first to join an empty registered channel became its operator, also from a linked server | `integration::an_empty_registered_channel_gives_nobody_operator_status`, `federation::joining_an_empty_registered_channel_elsewhere_makes_no_operator` |
| 1.16.0 | `NAMES` and `WHO` showed `+i` users of linked servers | `federation::remote_users_are_as_visible_as_local_ones` |
| 1.16.1 | A client that requested both versions of `draft/metadata` was refused all its capabilities | `integration::both_metadata_versions_at_once_mean_version_3` |
| 1.17.0 | The start of a bot's multiline batch, and its messages in history, had no `bot` tag | `integration::a_multiline_batch_of_a_bot_is_tagged_like_a_single_message`, `integration::a_multiline_batch_of_a_bot_is_tagged_on_linked_servers` |
| 1.17.0 | The `REDACT` of a direct message went to devices without `draft/message-redaction` if another device of the user had it | `integration::a_deletion_reaches_only_the_devices_that_know_it` |
| 1.17.0 | A verification code that could not be sent, or was not used in time, also deleted another account that had the name by then, or one that had been verified all the same | `integration::a_failed_mail_undoes_only_its_own_registration`, `connection::the_end_of_a_registration_spares_its_successor` |
| 1.17.0 | Whoever logged in while the account was being deleted was told that it had worked | `connection::a_login_fails_if_its_account_goes_meanwhile`, `connection::a_registration_does_not_log_in_to_another_account_of_the_name` |
| 1.17.0 | With `[multiclient] rejoin`, whoever registered the name of a deleted account was put into its channels | `integration::rejoin_does_not_hand_the_channels_of_a_deleted_account_to_its_successor`, `integration::a_user_of_a_deleted_account_leaves_no_channels_to_its_successor`, `integration::rejoin_forgets_accounts_taken_out_of_the_configuration`, `integration::rejoin_goes_on_with_what_an_earlier_version_stored`, `state::deleting_an_account_spares_the_channels_of_the_next_one` |
| 1.17.0 | `REHASH` took all accounts away until the new configuration was in place, and those that could not be read counted as deleted | `integration::accounts_do_not_go_away_while_the_configuration_is_read`, `integration::rejoin_survives_accounts_that_cannot_be_read` |
| 1.17.0 | The end of an account logged out who was logged in to the next one of the name by then | `state::the_end_of_an_account_spares_the_sessions_of_the_next_one`, `command::a_forced_logout_is_only_for_the_login_it_was_asked_for`, `account::a_record_of_this_server_leaves_the_key_as_it_is` |
| 1.17.0 | A SCRAM login begun with the password of a deleted or changed account was let in, even to the next account of the name | `command::a_login_is_to_the_account_whose_password_was_checked`, `command::a_login_fails_if_its_account_goes_while_the_password_is_checked` |
| 1.17.0 | Two accounts of one name, registered in the same millisecond on servers that were not linked, stayed apart with two passwords and counted as the same account | `federation::accounts_registered_at_the_same_time_become_one_on_every_server`, `account::servers_agree_on_one_of_two_accounts_registered_at_the_same_time`, `account::an_account_stays_the_same_with_servers_that_do_not_know_its_id`, `account::a_linked_server_sets_no_key_that_is_not_an_id`, `integration::a_replaced_account_ends_its_logins_only`, `chanreg::the_row_of_another_account_made_at_the_same_time_is_left_alone` |
| 1.17.0 | The deletion of an account, arriving late from a linked server, deleted another account that had the name by then | `federation::a_late_deletion_spares_another_account_of_the_name` |

## Keeping it current

- A PR that adds a feature, or changes how two features interact, adds or
  updates a row here. The PR template asks for it.
- A fix for a bug that crossed features adds its test to the regression
  table.
- `ci/test-matrix/check.py` fails CI when a test named here no longer
  exists. Rename the reference along with the test.
- A **gap** row stays visible until a test closes it. Don't delete a row
  because it is uncovered.
