setup() {
  load "$(pwd)/test/test_helper/common-setup"
  _common_setup
  load "$testingdir/test_helper/launch-imapd"
  load "$testingdir/test_helper/kill-imapd"

  export RUST_LOG=${TEST_OVERRIDE_RUST_LOG:-info}
  export AMCHECK_ENVIRONMENT=test
  export AMCHECK_CONFIG_FILE="$thistestdir/settings.json5"
  export BATSLIB_TEMP_PRESERVE_ON_FAILURE=1

  tempdir_parent="$(temp_make)"
  mail_tempdir="$tempdir_parent/mail"
  config_tempdir="$tempdir_parent/config"
  mkdir -p "$mail_tempdir" "$config_tempdir"

  export AMCHECK_STATE_FILE="$config_tempdir/state.json"

}

run_with_fmt() {
  cargo run "$@" | sed 's/^\s*//' | fmt -w 2500
}

@test "checker test" {
  _launch_imapd "$thistestdir/initial_mail/" "$testingdir/dovecot_based/" "$mail_tempdir/" "$config_tempdir/" 3>&-

  # Update the mail date on one mail to make it recent
  newdate="$(date -d '1 hour ago' -R)"
  sed -r -i "s/Fri, 01 Jan 1999.*/$newdate/" "$mail_tempdir/amcheck_storage/new/1725336071.108351_3.2b60b02dea90"

  # Force a build so the lines below line up correctly, without extra compilation stuff
  run cargo build
  assert_success

  run run_with_fmt check

  refute_output --partial "failed"
  refute_output --partial "error"
  refute_output --partial "warning"

  # We are very specific with the exact layout of the output because sometimes
  # changes have accidentally run too many checks
  assert_line --index 4 --regexp 'WARN.*CHECK FAILED for check .Artificial BodyCheckAny. for 4 mails'
  assert_line --index 5 --partial "CHECK FAILED DETAILS for check 'Artificial BodyCheckAny': mail from '\"(Cron Daemon)\" <root@mysite.org>' with subject 'Cron <root@bbox> /opt/puppetlabs/bin/puppet agent -t 2>&1 | grep -Ev '^.......(notice): '' and date '2023-01-01 12:16:25.0 -08:00:00'"
  assert_line --index 6 --partial "CHECK FAILED DETAILS for check 'Artificial BodyCheckAny': mail from '\"(Cron Daemon)\" <root@mysite.org>' with subject 'Cron <root@bbox> /opt/puppetlabs/bin/puppet agent -t 2>&1 | grep -Ev '^.......(notice): '' and date '1999-01-01 12:16:25.0 -08:00:00'"
  assert_line --index 7 --partial "CHECK FAILED DETAILS for check 'Artificial BodyCheckAny': mail from '\"\" <not.a.puppet.match@test.org>' with subject 'Does Not Match For Puppet' and date '1999-01-01 12:16:25.0 -08:00:00'"
  assert_line --index 8 --partial "CHECK FAILED DETAILS for check 'Artificial BodyCheckAny': mail from '\"root\" <root@mysite.org>' with subject 'Cron <root@abox> /usr/local/bin/rsync_backup_wrapper --config /usr/local/etc/rsync_backup_drive_config.yaml' and date '2023-12-01 14:31:01.0 -08:00:00'"

  assert_line --index 9 --regexp 'WARN.*CHECK FAILED for check .Artificial BodyCheckAll. for 1 mails'
  assert_line --index 10 --partial "CHECK FAILED DETAILS for check 'Artificial BodyCheckAll': mail from '\"(Cron Daemon)\" <root@mysite.org>' with subject 'Cron <root@bbox> /opt/puppetlabs/bin/puppet agent -t 2>&1 | grep -Ev '^.......(notice): '' and date '1999-01-01 12:16:25.0 -08:00:00'"

  assert_line --index 11 --regexp 'WARN.*CHECK FAILED for check .Artificial BodyCheckRegex. for 1 mails'
  assert_line --index 12 --partial "CHECK FAILED DETAILS for check 'Artificial BodyCheckRegex': mail from '\"(Cron Daemon)\" <root@mysite.org>' with subject 'Cron <root@bbox> /opt/puppetlabs/bin/puppet agent -t 2>&1 | grep -Ev '^.......(notice): '' and date '2023-01-01 12:16:25.0 -08:00:00'"

  assert_line --index 13 --regexp 'WARN.*CHECK FAILED for check .Check for shallow count 0 failure. for 0 mails.*tree_head_type.*"CountCheck 1 mails"'

  assert_line --index 14 --regexp 'WARN.*CHECK FAILED for check .Check for deep count 0 failure. for 0 mails.*tree_head_type.*"CountCheck 1 mails"'

  assert_line --index 15 --regexp 'amcheck.*Deleting 2 mails.*name.*"Puppet Runs OK And At Least Once In The Past Day".*tree_head_type.*"Action Delete".*tree_head_type.*"DateCheck 1 days".*tree_head_type.*"BodyCheckAll ...Notice: Applied catalog in'
  assert_line --index 16 --regexp 'amcheck.*Check .Puppet Runs OK And At Least Once In The Past Day. passed with 1 mails'
  assert_line --index 17 --regexp 'WARN.*CHECK FAILED for check .Puppet Runs OK And At Least Once In The Past Day. for 1 mails'
  assert_line --index 18 --partial "CHECK FAILED DETAILS for check 'Puppet Runs OK And At Least Once In The Past Day': mail from '\"(Cron Daemon)\" <root@mysite.org>' with subject 'Cron <root@bbox> /opt/puppetlabs/bin/puppet agent -t 2>&1 | grep -Ev '^.......(notice): '' and date '2023-01-01 12:16:25.0 -08:00:00'"

  assert_line --index 19 --regexp 'amcheck.*Deleting 1 mails.*name.*"delete rsync_backup_wrapper mail".*tree_head_type.*"Action Delete".*tree_head_type.*"MatchCheck .."'

  assert [ ${#lines[@]} -eq 21 ]

  assert_success

  run run_with_fmt list

  assert_line --index 2 '1: Bad Check Artificial BodyCheckAny final remaining bad email count 2 path BodyCheckAny ["Error", "damaged", "moo"] -> matched (4 mails) most recent email 2023-01-01 12:16:25.0 -08:00:00'
  assert_line --index 3 '2: Bad Check Artificial BodyCheckAll final remaining bad email count 0 path BodyCheckAll ["catalog", "moo", "cow"] -> matched (1 mails) most recent email NONE'
  assert_line --index 4 '3: Bad Check Artificial BodyCheckRegex final remaining bad email count 1 path BodyCheckRegex Regex("Server Error.*node") -> matched (1 mails) most recent email 2023-01-01 12:16:25.0 -08:00:00'
  assert_line --index 5 '4: Bad Check Check for shallow count 0 failure final remaining bad email count 0 path BodyCheckAll ["wibble"] -> matched (0 mails) / DateCheck 1 days -> older than (0 mails) / BodyCheckAll ["in"] -> matched (0 mails) / CountCheck 1 mails -> less (0 mails) most recent email NONE'
  assert_line --index 6 '5: Bad Check Check for deep count 0 failure final remaining bad email count 0 path BodyCheckAll ["alert panic"] -> not matched (4 mails) / DateCheck 1 days -> older than (3 mails) / BodyCheckAll ["wibble"] -> matched (0 mails) / CountCheck 1 mails -> less (0 mails) most recent email NONE'
  assert_line --index 7 '6: Bad Check Puppet Runs OK And At Least Once In The Past Day final remaining bad email count 1 path BodyCheckAll ["Notice: Applied catalog in"] -> not matched (1 mails) most recent email 2023-01-01 12:16:25.0 -08:00:00'

  assert_success

  run run_with_fmt show 1 2

  assert_line --index 2 '1: Bad Check Artificial BodyCheckAny final remaining bad email count 2 path BodyCheckAny ["Error", "damaged", "moo"] -> matched (4 mails)'
  assert_line --index 3 'Subject: Does Not Match For Puppet Date: 1999-01-01 12:16:25.0 -08:00:00 From: "" <not.a.puppet.match@test.org>'
  assert_line --index 4 --partial 'Notice: Applied catalog in 15.28 second'

  assert_success

  run "$testingdir/dovecot_based/maildir_diff.sh" "$mail_tempdir" "$thistestdir/target_mail_1/"

  assert_success

  run run_with_fmt delete 1

  assert_line --index 2 --partial "Deleting 2 mails for check 'Artificial BodyCheckAny'"

  assert_success

  run "$testingdir/dovecot_based/maildir_diff.sh" "$mail_tempdir" "$thistestdir/target_mail_2/"

  assert_success
}

teardown() {
  # We do this here in case the tests fails early
  _kill_imapd

  # Note the existence of BATSLIB_TEMP_PRESERVE and
  # BATSLIB_TEMP_PRESERVE_ON_FAILURE ; see 
  # https://github.com/ztombol/bats-file?tab=readme-ov-file#working-with-temporary-directories
  #
  # The "yes" is in answer to "rm: remove write-protected regular empty file?"
  yes | temp_del "$tempdir_parent"
}
