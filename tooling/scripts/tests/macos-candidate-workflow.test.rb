#!/usr/bin/env ruby
# Exercise the actual shell gate, without signing credentials or a GitHub runner.
require 'yaml'
require 'open3'
require 'json'
require 'digest'
require 'fileutils'
require 'tmpdir'

root = File.expand_path('../../..', __dir__)
workflow = YAML.load_file(File.join(root, '.github/workflows/macos-release.yml'))
trigger = workflow['on'] || workflow[true] # Psych may apply YAML 1.1 boolean keys.
input = trigger.fetch('workflow_dispatch').fetch('inputs').fetch('candidate_only')
abort 'candidate signing must be explicit and default off' unless input['type'] == 'boolean' && input['default'] == false
abort 'candidate workflow must not gain release-write permissions' unless workflow['permissions'] == { 'contents' => 'read' }
gate = workflow.fetch('jobs').fetch('branch').fetch('steps').first.fetch('run')
candidate_env = workflow.fetch('env', {})
cases = [
  ['true', 'branch', 'refs/heads/release/macos', true],
  ['true', 'branch', 'refs/heads/stability/desktop-0.0.75-20261005', false],
  ['true', 'branch', 'refs/heads/stability/desktop-0.0.74-20260926', false],
  ['true', 'branch', 'refs/heads/stability/desktop-0.0.75-20261005-unreviewed', false],
  ['true', 'branch', 'refs/pull/276/merge', false],
  ['true', 'branch', 'refs/heads/main', false],
  ['true', 'tag', 'refs/tags/tono-macos-0.0.75-build75', false],
  ['false', 'branch', 'refs/heads/release/macos', true],
  ['false', 'branch', 'refs/heads/main', false],
  ['false', 'branch', 'refs/heads/stability/desktop-0.0.75-20261005', false],
  ['false', 'tag', 'refs/tags/tono-macos-0.0.75-build75', false],
]
cases.each do |candidate, type, ref, expected|
  output, status = Open3.capture2e(
    candidate_env.merge('CANDIDATE_ONLY' => candidate, 'GITHUB_REF_TYPE' => type, 'GITHUB_REF' => ref,
                        'UPDATE_RELEASE_SEQUENCE' => '7401'),
    '/bin/bash', '-c', gate
  )
  abort "wrong branch admission: #{candidate} #{ref}\n#{output}" unless status.success? == expected
end

# A release build with no v1 installed floor ships bytes every later v1 update refuses
# (UpdatePackage.swift), so both release workflows must stop at the ref gate instead.
{ 'macos-release.yml' => { 'CANDIDATE_ONLY' => 'false', 'GITHUB_REF' => 'refs/heads/release/macos' },
  'windows-release.yml' => { 'GITHUB_REF' => 'refs/heads/release/windows' } }.each do |name, ref_env|
  release = YAML.load_file(File.join(root, '.github/workflows', name))
  step = release.fetch('jobs').fetch('branch').fetch('steps').first
  literal = step.fetch('env', {}).reject { |_, value| value.to_s.include?('${{') }
  env = release.fetch('env', {}).merge(literal).merge(ref_env).merge('GITHUB_REF_TYPE' => 'branch')
  ['', '0', '07401', '+7401', '-1', 'abc', 'null', '9007199254740992', '99999999999999999'].each do |sequence|
    _, status = Open3.capture2e(env.merge('UPDATE_RELEASE_SEQUENCE' => sequence), '/bin/bash', '-c', step.fetch('run'))
    abort "#{name} admitted a release build with update_release_sequence #{sequence.inspect}" if status.success?
  end
  ['7401', '9007199254740991'].each do |sequence|
    output, status = Open3.capture2e(env.merge('UPDATE_RELEASE_SEQUENCE' => sequence), '/bin/bash', '-c', step.fetch('run'))
    abort "#{name} refused a release build with sequence #{sequence}:\n#{output}" unless status.success?
  end
  abort "#{name} gate must read the dispatch input" unless step.fetch('env', {})['UPDATE_RELEASE_SEQUENCE'] == "${{ inputs.update_release_sequence || '' }}"
end
# A candidate may omit the sequence, but one it is given must be valid.
mac_gate = workflow.fetch('jobs').fetch('branch').fetch('steps').first.fetch('run')
candidate = candidate_env.merge('CANDIDATE_ONLY' => 'true', 'GITHUB_REF' => candidate_env.fetch('CANDIDATE_REF'))
_, status = Open3.capture2e(candidate.merge('UPDATE_RELEASE_SEQUENCE' => '0'), '/bin/bash', '-c', mac_gate)
abort 'candidate admitted an invalid update_release_sequence' if status.success?
puts 'release workflows: a missing or invalid update_release_sequence is refused before any build'
appcast = workflow.fetch('jobs').fetch('validate-appcast')
expected_guard = "${{ !(github.event_name == 'workflow_dispatch' && inputs.candidate_only) }}"
abort 'candidate must not enter the Sparkle-key environment' unless appcast['if'] == expected_guard
abort 'appcast environment must retain its existing gate' unless appcast['environment'] == 'macos-appcast'
puts "macOS candidate workflow: #{cases.length} branch cases and update-authority guards passed"

# The signing utility is independent of the removed App runtime dependency.
# Execute the actual workflow shell with corrupt downloaded bytes; extraction
# and executable discovery must never run before the checksum succeeds.
signer_step = appcast.fetch('steps').find { |step| step['name'] == 'Locate the pinned Sparkle 2.10.0 sign_update tool' }.fetch('run')
abort 'signer must not depend on the App package graph' if signer_step.include?('resolvePackageDependencies')
abort 'signer archive pin must match Sparkle 2.10.0 Package.swift' unless signer_step.include?('17e28312b8e18ab7cdbbe09a6fb28cc55a5479ec6c371dbc07cdecd2a14fd959')
Dir.mktmpdir('tono-signer-pin-') do |directory|
  stub = <<~SH
    curl() {
      while [ "$#" -gt 0 ]; do
        if [ "$1" = --output ]; then shift; printf 'corrupt archive' > "$1"; return 0; fi
        shift
      done
      return 1
    }
    ditto() { touch "$RUNNER_TEMP/extraction-was-reached"; }
  SH
  _, status = Open3.capture2e({ 'RUNNER_TEMP' => directory }, '/bin/bash', '-c', stub + signer_step, chdir: root)
  abort 'signer download accepted changed bytes' if status.success?
  abort 'unverified signer archive was extracted' if File.exist?(File.join(directory, 'extraction-was-reached'))
end
puts 'independent Sparkle signer: corrupted download refuses before extraction (no keys or network)'

# Execute both remaining production candidate boundaries, not just the first ref gate.
build_steps = workflow.fetch('jobs').fetch('build').fetch('steps')
source_gate = build_steps.find { |step| step['name'] == 'Require the macOS release line' }.fetch('run')
source, status = Open3.capture2e('git', 'rev-parse', 'HEAD', chdir: root)
abort 'cannot resolve the actual test checkout' unless status.success?
source = source.strip
environment = candidate_env.merge('CANDIDATE_ONLY' => 'true', 'GITHUB_SHA' => source,
                                  'GITHUB_REF' => 'refs/heads/release/macos')
output, status = Open3.capture2e(environment, '/bin/bash', '-c', source_gate, chdir: root)
abort "0.0.89 source must pass the second candidate gate:\n#{output}" unless status.success?
_, status = Open3.capture2e(environment.merge('GITHUB_SHA' => '0' * 40), '/bin/bash', '-c', source_gate, chdir: root)
abort 'candidate gate accepted a different source checkout' if status.success?

# The XCTest target executes the embedded helper; the committed binary is stale, so the
# current helper must be built first (run 37714743032 lost the 7504 candidate to it).
helper_index = build_steps.index { |step| step['run'].to_s.include?('tooling/scripts/build-core-helper.sh') }
xctest_index = build_steps.index { |step| step['name'] == 'TonoTests XCTest target' }
abort 'the release XCTest step must run after build-core-helper.sh' unless helper_index && xctest_index && helper_index < xctest_index

manifest_step = build_steps.find { |step| step['name'] == 'Record signed candidate provenance without update authority' }
abort 'candidate provenance must stay candidate-only' unless manifest_step['if'] == "github.event_name == 'workflow_dispatch' && inputs.candidate_only"
signing_index = build_steps.index { |step| step['name'] == 'Build, sign and notarize the release archive' }
abort 'candidate provenance must follow signing/notarization verification' unless signing_index && build_steps.index(manifest_step) > signing_index
Dir.mktmpdir('tono-candidate-manifest-') do |directory|
  name = 'Tono-0.0.89-build90-arm64'
  release = File.join(directory, 'release')
  contents = File.join(release, name + '.app', 'Contents')
  files = [name + '.zip', name + '.app/Contents/MacOS/Tono',
           name + '.app/Contents/Resources/tono-core-helper', name + '.app/Contents/Resources/sing-box']
  files.each do |relative|
    path = File.join(release, relative)
    FileUtils.mkdir_p(File.dirname(path))
    File.write(path, "synthetic manifest fixture: #{relative}")
  end
  plist = <<~PLIST
    <?xml version="1.0" encoding="UTF-8"?>
    <plist version="1.0"><dict>
    <key>CFBundleShortVersionString</key><string>0.0.89</string>
    <key>CFBundleVersion</key><string>90</string>
    </dict></plist>
  PLIST
  File.write(File.join(contents, 'Info.plist'), plist)
  stamp_path = File.join(contents, 'Resources/tono-build-source.json')
  stamp = { 'commit' => source, 'dirty' => false, 'configuration' => 'Release', 'releaseSequence' => 7702 }
  File.write(stamp_path, JSON.generate(stamp))
  manifest_env = environment.merge('RUNNER_TEMP' => directory, 'ARTIFACT_NAME' => name,
                                   'TONO_UPDATE_RELEASE_SEQUENCE' => '7702')
  output, status = Open3.capture2e(manifest_env, '/bin/bash', '-c', manifest_step.fetch('run'))
  abort "0.0.89 artifact must pass the candidate manifest boundary:\n#{output}" unless status.success?
  report = JSON.parse(File.read(File.join(release, 'candidate-manifest.json')))
  abort 'manifest must describe actual 0.0.89/build90 bytes and source' unless report.values_at('version', 'build', 'source') == ['0.0.89', 90, source]
  abort 'manifest must bind the sealed installed floor' unless report['releaseSequence'] == 7702
  abort 'candidate must not claim release or Sparkle authority' unless report.values_at('candidateOnly', 'releaseAccepted', 'sparkleSigned') == [true, false, false]
  expected_files = files.map { |relative| { 'name' => relative, 'sha256' => Digest::SHA256.file(File.join(release, relative)).hexdigest } }
  abort 'candidate manifest must fingerprint every shipped component' unless report['files'] == expected_files
  File.write(stamp_path, JSON.generate(stamp.merge('dirty' => true)))
  _, status = Open3.capture2e(manifest_env, '/bin/bash', '-c', manifest_step.fetch('run'))
  abort 'candidate manifest accepted a dirty sealed source stamp' if status.success?
  File.write(stamp_path, JSON.generate(stamp.merge('commit' => '0' * 40)))
  _, status = Open3.capture2e(manifest_env, '/bin/bash', '-c', manifest_step.fetch('run'))
  abort 'candidate manifest accepted another sealed source' if status.success?
  File.write(stamp_path, JSON.generate(stamp.merge('releaseSequence' => 7701)))
  _, status = Open3.capture2e(manifest_env, '/bin/bash', '-c', manifest_step.fetch('run'))
  abort 'candidate manifest accepted another sealed installed floor' if status.success?
  File.write(stamp_path, JSON.generate(stamp))
  # Signing is NOT exercised here. Old bundle identity must fail before a new receipt is written.
  File.write(File.join(contents, 'Info.plist'), plist.sub('0.0.89', '0.0.88').sub('>90<', '>89<'))
  _, status = Open3.capture2e(manifest_env, '/bin/bash', '-c', manifest_step.fetch('run'))
  abort 'candidate manifest accepted stale 0.0.88/build89 artifact bytes' if status.success?
end
puts 'macOS 0.0.89 build 90 candidate: exact checkout, source version, bundle identity and manifest digests verified (synthetic, unsigned fixtures)'

# Signing material and the token reach only the steps that use them.
signing_secret = /secrets\.(MACOS_DEVELOPER_ID_|APPLE_NOTARY_|MACOS_KEYCHAIN_|SPARKLE_ED_)/
abort 'signing secrets must not be injected at workflow level' if workflow.fetch('env', {}).to_s.match?(signing_secret)
workflow.fetch('jobs').each do |id, job|
  abort "#{id} must not inject signing secrets at job level" if job.fetch('env', {}).to_s.match?(signing_secret)
  if id == 'attest'
    # Build provenance only (decision 079 D8-A): OIDC plus attestation write, no
    # repository code, no secret, no condition that could skip it green.
    abort 'attest must hold exactly OIDC and attestation write' unless job['permissions'] == { 'contents' => 'read', 'id-token' => 'write', 'attestations' => 'write' }
    abort 'attest must run no repository code and see no secret' unless job.fetch('steps').map { |step| step.fetch('uses', '').split('@').first } == ['actions/download-artifact', 'actions/attest-build-provenance'] && !job.to_s.include?('secrets.')
    abort 'attest must not be skippable or fail open' if job.key?('if') || job.key?('continue-on-error') || job.fetch('steps').any? { |step| step.key?('if') || step.key?('continue-on-error') }
    abort 'no Sparkle signature or release proof without build provenance' unless Array(workflow.fetch('jobs').fetch('validate-appcast')['needs']).include?('attest')
    next
  end
  abort "#{id} must not gain write permissions" if job.fetch('permissions', {}).to_s.include?('write')
  job.fetch('steps', []).each do |step|
    next unless step.fetch('uses', '').start_with?('actions/checkout@')
    abort "#{id} checkout must not persist the token in .git/config" unless step.fetch('with', {})['persist-credentials'] == false
  end
end
puts 'macOS release secrets: step-scoped only; no write permission outside the provenance-only attest job; checkouts do not persist credentials'

# Reusable qualification and its caller share one immutable artifact namespace.
qualification = YAML.load_file(File.join(root, workflow.fetch('jobs').fetch('qualify').fetch('uses')))
core_uploads = [qualification, workflow].flat_map do |config|
  config.fetch('jobs').values.flat_map { |job| job.fetch('steps', []) }.select do |step|
    step.fetch('uses', '').start_with?('actions/upload-artifact@') && step.fetch('with', {})['name'] == 'sing-box-darwin-arm64'
  end
end
abort 'release must use the qualified Core artifact, not upload the same immutable name twice' unless core_uploads.length == 1
puts 'macOS release Core input: one immutable artifact shared with qualification'

steps = appcast.fetch('steps')
export_step = steps.find { |step| step['name'] == 'Export public signature and provenance for physical acceptance' }
abort 'public release proof must be exported, not signing material' unless export_step && export_step.fetch('with').fetch('path').lines.map(&:strip) == [
  '${{ runner.temp }}/enclosure.sig', '${{ runner.temp }}/release-receipt.json'
]
validation_index = steps.index { |step| step['name'] == 'Validate the appcast entry against the exact bytes users download' }
abort 'proof export must follow actual signature validation without always()' unless validation_index && steps.index(export_step) > validation_index && !export_step.key?('if')
puts 'macOS release proof: only public signature/receipt, after validation, under existing environment gate'

validation = steps.fetch(validation_index).fetch('run')
pipeline = validation[/node tooling\/scripts\/publish-macos-appcast\.mjs.*?\| tee [^\n]+/m]
abort 'missing actual appcast validation pipeline' unless pipeline
Dir.mktmpdir('tono-appcast-failure-test-') do |directory|
  variables = pipeline.scan(/\$([A-Za-z_][A-Za-z0-9_]*)/).flatten.uniq.to_h { |name| [name, 'fixture'] }
  variables['RUNNER_TEMP'] = directory
  [0, 42].each do |exit_code|
    script = validation.lines.first + "node() { return #{exit_code}; };\n" + pipeline
    _, result = Open3.capture2e(variables, '/bin/bash', '-c', script)
    abort "appcast validation failure was masked by tee: #{exit_code} => #{result.exitstatus}" unless result.exitstatus == exit_code
  end
end
abort 'release URL must use the publisher default download host' unless File.read(File.join(root, '.github/workflows/macos-release.yml')).include?('enclosure_url=https://releases.afk.ccwu.cc/download/')
puts 'macOS appcast pipeline: success and failure exit codes propagate; canonical download host'

# Release speedup guards: branch runs before platform-scoped qualify, and ci-tests skips TonoTests only on an exact-SHA green ci-gate run with macos / unit-tests success.
qualify_job = workflow.fetch('jobs').fetch('qualify')
abort 'branch must gate qualify so bad refs fail before provisioning runners' unless Array(qualify_job['needs']).include?('branch') && !workflow.fetch('jobs').fetch('branch').key?('needs')
abort 'macos-release must scope qualification to platform: macos' unless qualify_job.dig('with', 'platform') == 'macos'
abort 'qualify macos must run sing-box-input and macos-policy while skipping windows jobs' unless qualification.dig('jobs', 'sing-box-input', 'if') == "inputs.platform != 'windows'" && qualification.dig('jobs', 'windows-core', 'if') == "inputs.platform != 'macos'"
ci_tests_step = build_steps.find { |step| step['id'] == 'ci-tests' }
abort 'ci-tests lookup step is missing' unless ci_tests_step
xctest_step = build_steps.find { |step| step['name'] == 'TonoTests XCTest target' }
abort 'TonoTests XCTest target must gate on ci-tests output' unless xctest_step['if'] == "steps.ci-tests.outputs.skip_xctest != 'true'"
Dir.mktmpdir('tono-ci-tests-') do |directory|
  out_file = File.join(directory, 'github_output')
  script = ci_tests_step.fetch('run')
  base_env = {
    'GITHUB_OUTPUT' => out_file,
    'GITHUB_REPOSITORY' => 'raydocs/tono',
    'GITHUB_SHA' => source,
    'GH_TOKEN' => 'fixture-token',
    'FORCE_FULL_TESTS' => 'false',
  }
  run_lookup = lambda do |stub_body, extra_env = {}|
    File.write(out_file, '')
    _, st = Open3.capture2e(base_env.merge(extra_env), '/bin/bash', '-c', stub_body + "\n" + script)
    abort "ci-tests lookup failed unexpectedly: #{st}" unless st.success?
    File.read(out_file)
  end
  api_fail = 'gh() { return 1; }'
  abort 'API error must fail closed to skip_xctest=false' unless run_lookup.call(api_fail).include?('skip_xctest=false')
  green_pass = <<~'SH'
    gh() {
      case "$2" in
        *workflows/ci-gate.yml/runs*) printf '{"workflow_runs":[{"id":123,"conclusion":"success"}]}' ;;
        *actions/runs/123/jobs*) printf '{"jobs":[{"name":"macos / unit-tests","conclusion":"success"}]}' ;;
        *) return 1 ;;
      esac
    }
  SH
  abort 'exact green ci-gate must set skip_xctest=true' unless run_lookup.call(green_pass).include?('skip_xctest=true')
  abort 'force_full_tests must override ci-gate skip' unless run_lookup.call(green_pass, 'FORCE_FULL_TESTS' => 'true').include?('skip_xctest=false')
  skipped_unit = green_pass.sub('"conclusion":"success"}', '"conclusion":"skipped"}')
  abort 'skipped macos / unit-tests must not skip TonoTests' unless run_lookup.call(skipped_unit).include?('skip_xctest=false')
  # Merge commit tests (real temp git repo)
  git_run = lambda do |repo, *args|
    out, st = Open3.capture2e('git', '-C', repo, *args)
    abort "git #{args.join(' ')} failed:\n#{out}" unless st.success?
    out.strip
  end
  ff_repo = File.join(directory, 'merge-same-tree')
  FileUtils.mkdir_p(ff_repo)
  git_run.call(ff_repo, 'init', '-b', 'main')
  git_run.call(ff_repo, 'config', 'user.email', 'ci@example.com')
  git_run.call(ff_repo, 'config', 'user.name', 'CI')
  File.write(File.join(ff_repo, 'a.txt'), "v1\n")
  git_run.call(ff_repo, 'add', 'a.txt')
  git_run.call(ff_repo, 'commit', '-m', 'base')
  git_run.call(ff_repo, 'checkout', '-b', 'pr')
  File.write(File.join(ff_repo, 'a.txt'), "v2\n")
  git_run.call(ff_repo, 'commit', '-am', 'pr change')
  pr_sha = git_run.call(ff_repo, 'rev-parse', 'HEAD')
  git_run.call(ff_repo, 'checkout', 'main')
  git_run.call(ff_repo, 'merge', '--no-ff', 'pr', '-m', 'merge pr')
  merge_same_sha = git_run.call(ff_repo, 'rev-parse', 'HEAD')
  pr_only_stub = <<~SH
    gh() {
      case "$2" in
        *workflows/ci-gate.yml/runs?head_sha=#{pr_sha}*) printf '{"workflow_runs":[{"id":456,"conclusion":"success"}]}' ;;
        *actions/runs/456/jobs*) printf '{"jobs":[{"name":"macos / unit-tests","conclusion":"success"}]}' ;;
        *workflows/*/runs*) printf '{"workflow_runs":[]}' ;;
        *) return 1 ;;
      esac
    }
  SH
  File.write(out_file, '')
  _, st = Open3.capture2e(base_env.merge('GITHUB_SHA' => merge_same_sha), '/bin/bash', '-c', pr_only_stub + "\n" + script, chdir: ff_repo)
  abort 'merge-same-tree failed' unless st.success?
  abort 'merge commit with exact tree matching PR head must set skip_xctest=true' unless File.read(out_file).include?('skip_xctest=true')

  diff_repo = File.join(directory, 'merge-diff-tree')
  FileUtils.mkdir_p(diff_repo)
  git_run.call(diff_repo, 'init', '-b', 'main')
  git_run.call(diff_repo, 'config', 'user.email', 'ci@example.com')
  git_run.call(diff_repo, 'config', 'user.name', 'CI')
  File.write(File.join(diff_repo, 'a.txt'), "v1\n")
  git_run.call(diff_repo, 'add', 'a.txt')
  git_run.call(diff_repo, 'commit', '-m', 'base')
  git_run.call(diff_repo, 'checkout', '-b', 'pr2')
  File.write(File.join(diff_repo, 'b.txt'), "pr2\n")
  git_run.call(diff_repo, 'add', 'b.txt')
  git_run.call(diff_repo, 'commit', '-m', 'pr2 change')
  pr2_sha = git_run.call(diff_repo, 'rev-parse', 'HEAD')
  git_run.call(diff_repo, 'checkout', 'main')
  File.write(File.join(diff_repo, 'c.txt'), "main\n")
  git_run.call(diff_repo, 'add', 'c.txt')
  git_run.call(diff_repo, 'commit', '-m', 'main diverged')
  git_run.call(diff_repo, 'merge', '--no-ff', 'pr2', '-m', 'merge diverged')
  merge_diff_sha = git_run.call(diff_repo, 'rev-parse', 'HEAD')
  pr2_stub = pr_only_stub.sub(pr_sha, pr2_sha)
  File.write(out_file, '')
  _, st = Open3.capture2e(base_env.merge('GITHUB_SHA' => merge_diff_sha), '/bin/bash', '-c', pr2_stub + "\n" + script, chdir: diff_repo)
  abort 'merge-diff-tree failed' unless st.success?
  abort 'diverged merge commit whose tree differs from PR head must fail closed to skip_xctest=false' unless File.read(out_file).include?('skip_xctest=false')
end
puts 'macOS release speedup guards: platform-scoped qualify and fail-closed ci-tests gate verified'
