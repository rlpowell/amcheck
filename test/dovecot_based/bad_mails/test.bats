setup() {
  load "$(pwd)/test/test_helper/common-setup"
  _common_setup
  load "$testingdir/test_helper/launch-imapd"
  load "$testingdir/test_helper/kill-imapd"

  export RUST_LOG=${TEST_OVERRIDE_RUST_LOG:-info}
  export AMCHECK_ENVIRONMENT=test
  export AMCHECK_CONFIG_FILE="$thistestdir/settings.json5"
  export AMCHECK_STATE_FILE="/tmp/state.json"

  tempdir_parent="$(temp_make)"
  mail_tempdir="$tempdir_parent/mail"
  config_tempdir="$tempdir_parent/config"
  mkdir -p "$mail_tempdir" "$config_tempdir"
}

@test "bad mails test" {
  _launch_imapd "$thistestdir/initial_mail/" "$testingdir/dovecot_based/" "$mail_tempdir/" "$config_tempdir/" 3>&-

  run cargo run move
  assert_output --regexp 'WARN.*Mail format error: No addresses found'
  assert_output --regexp 'WARN.*Mail format error: Couldn.t convert a name in an Address to UTF-8'
  assert_output --regexp 'WARN.*Mail format error: Couldn.t convert a local part ..mailbox.. in an Address to UTF-8'
  assert_output --regexp 'WARN.*Mail format error: Couldn.t convert a host in an Address to UTF-8'
  assert_output --regexp 'WARN.*Mail format error: Mail Subject was not valid utf-8'
  assert_output --regexp 'WARN.*Mail format error: No Subject found'
  assert_output --regexp 'WARN.*Mail format error: Mail Date was not valid utf-8'
  assert_output --regexp 'WARN.*Mail format error: No Date found'
  assert_success

  # Put bad mail in place
  cp test/dovecot_based/bad_mails/bad_body_1.abox "$mail_tempdir/amcheck_storage/new/1702449998.287739_5.abox"

  run cargo run check
  assert_output --partial 'Mail body was not valid utf-8'
  assert_failure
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
