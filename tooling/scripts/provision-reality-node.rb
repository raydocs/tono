#!/usr/bin/env ruby
# frozen_string_literal: true

require "digest"
require "fileutils"
require "ipaddr"
require "json"
require "open3"
require "optparse"
require "rbconfig"
require "securerandom"
require "shellwords"
require "tmpdir"
require "yaml"

# Xray >= v26.9.8 enforces X25519MLKEM768 in REALITY ClientHello, which breaks
# Tono's pinned sing-box (SagerNet/sing-box#4520) and legacy mihomo clients.
# Keep Xray pinned to v26.3.27 until all client cores support it.
# The next pin is ready: version and digests in remote/upgrade-tono-xray.sh.
XRAY_VERSION = "v26.3.27"
XRAY_ASSETS = {
  "x86_64" => {
    name: "Xray-linux-64.zip",
    sha256: "23cd9af937744d97776ee35ecad4972cf4b2109d1e0fe6be9930467608f7c8ae",
  },
  "aarch64" => {
    name: "Xray-linux-arm64-v8a.zip",
    sha256: "4d30283ae614e3057f730f67cd088a42be6fdf91f8639d82cb69e48cde80413c",
  },
}.freeze
# Official hysteria app/v2.14.0. SHA-256 digests verified against apernet/hysteria
# GitHub release assets for linux-amd64 and linux-arm64.
HYSTERIA_VERSION = "v2.14.0"
HYSTERIA_ASSETS = {
  "x86_64" => {
    name: "hysteria-linux-amd64",
    sha256: "fc25edff9948708cb00a4ff01f3bccde677660aca050133bb1ad46c6860362d2",
  },
  "aarch64" => {
    name: "hysteria-linux-arm64",
    sha256: "e7c52241299fe85aba11e9d36e85d8d88ddbb5799ac0e33d272219d20e313bab",
  },
}.freeze
# The Reality front is measured, not picked. Every consumer of that measurement
# reads the same file, so re-measuring cannot leave one of them behind.
REALITY_FRONTS = JSON.parse(File.read(File.expand_path("reality-fronts.json", __dir__))).freeze
DEFAULT_REALITY_TARGET = REALITY_FRONTS.fetch("default")
# Fronts verified per node in production. A re-provision of one of these nodes
# defaults to its own front, not the fleet default it was moved off.
NODE_REALITY_TARGETS = REALITY_FRONTS.fetch("nodeTargets", {}).freeze
SSH_OPTIONS = [
  "-o", "BatchMode=yes",
  "-o", "StrictHostKeyChecking=yes",
  "-o", "ConnectTimeout=10",
].freeze

class ProvisionError < StandardError; end

def fail!(message)
  raise ProvisionError, message
end

def valid_ssh_target!(value)
  fail!("--ssh must be an SSH config alias or user@host without spaces.") unless
    value&.match?(/\A(?!-)[A-Za-z0-9_.@-]+\z/)
  value
end

def valid_node_name!(value)
  name = value.to_s.strip
  fail!("--name must contain 1–80 printable characters.") if
    name.empty? || name.length > 80 || name.match?(/[[:cntrl:]]/)
  name
end

def valid_hostname!(value, flag)
  hostname = value.to_s.strip.downcase
  fail!("#{flag} must be a bounded DNS hostname.") unless
    hostname.bytesize <= 253 &&
    hostname.match?(/\A[a-z0-9](?:[a-z0-9.-]*[a-z0-9])?\z/) &&
    hostname.include?(".")
  hostname
end

def measured_unusable_front?(hostname)
  # The whole property failed the measurement, not one name under it.
  REALITY_FRONTS.fetch("unusable").any? do |domain|
    hostname == domain || hostname.end_with?(".#{domain}")
  end
end

def pinned_reality_target(node_name, server)
  NODE_REALITY_TARGETS[node_name] || NODE_REALITY_TARGETS[server.to_s]
end

def valid_server!(value)
  server = value.to_s.strip.downcase
  begin
    address = IPAddr.new(server)
    fail!("The managed server endpoint must be an IPv4 address or DNS hostname.") unless address.ipv4?
    return server
  rescue IPAddr::InvalidAddressError
    valid_hostname!(server, "--server")
  end
end

def fixed_remote_command(mode, arguments)
  invocation = Shellwords.join(["/bin/bash", "-s", "--", mode, *arguments.map(&:to_s)])
  "if [ \"$(id -u)\" -eq 0 ]; then exec #{invocation}; " \
    "else exec sudo -n #{invocation}; fi"
end

def run_remote(ssh_target, remote_script, mode, arguments)
  command = ["/usr/bin/ssh", *SSH_OPTIONS, "--", ssh_target, fixed_remote_command(mode, arguments)]
  stdout, stderr, status = Open3.capture3(*command, stdin_data: remote_script)
  unless status.success?
    detail = stderr.lines.last(8).join.strip
    fail!(detail.empty? ? "SSH #{mode} operation failed." : detail)
  end
  json_line = stdout.lines.reverse.find { |line| line.lstrip.start_with?("{") }
  fail!("The VPS returned no structured #{mode} result.") unless json_line
  JSON.parse(json_line)
rescue JSON::ParserError
  fail!("The VPS returned an invalid structured #{mode} result.")
ensure
  stdout&.replace("\0" * stdout.bytesize)
end

def resolved_ssh_hostname(ssh_target)
  stdout, stderr, status = Open3.capture3("/usr/bin/ssh", "-G", "--", ssh_target)
  fail!(stderr.strip.empty? ? "Could not resolve the SSH target configuration." : stderr.strip) unless status.success?
  hostname = stdout.each_line.filter_map do |line|
    key, value = line.split(nil, 2)
    value&.strip if key == "hostname"
  end.first
  valid_server!(hostname)
end

def private_output_path!(path)
  raw = path.to_s
  fail!("The node catalog output must be an absolute path.") unless raw.start_with?("/")
  expanded = File.expand_path(raw)
  if File.exist?(expanded) || File.symlink?(expanded)
    fail!("Refusing to overwrite the existing node catalog source: #{expanded}")
  end
  parent = File.dirname(expanded)
  ancestor = parent
  loop do
    fail!("The catalog path must not traverse a symlink.") if File.symlink?(ancestor)
    break if ancestor == "/"
    ancestor = File.dirname(ancestor)
  end
  if File.exist?(parent)
    stat = File.lstat(parent)
    fail!("The catalog directory must be a private directory, not a symlink.") unless stat.directory? && !stat.symlink?
    fail!("The catalog directory must be owned by the current user.") unless stat.uid == Process.uid
    fail!("The catalog directory must not be group/world accessible (chmod 700).") unless (stat.mode & 0o077).zero?
  end
  expanded
end

CLIENT_UUID_PLACEHOLDER = "{{TONO_CLIENT_UUID}}"
TEST_VLESS_UUID = /[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}/i

def write_private_yaml(path, document)
  parent = File.dirname(path)
  FileUtils.mkdir_p(parent, mode: 0o700)
  File.chmod(0o700, parent)
  temporary = "#{path}.new-#{SecureRandom.hex(8)}"
  File.open(temporary, File::WRONLY | File::CREAT | File::EXCL, 0o600) do |file|
    file.write(YAML.dump(document).sub(/\A---\s*\n/, ""))
    file.flush
    file.fsync
  end
  File.rename(temporary, path)
ensure
  File.delete(temporary) if defined?(temporary) && temporary && File.exist?(temporary)
end

# Isolated data-plane tests need the VPS's bootstrap UUID. The publisher
# refuses a real UUID: that would put every customer on one shared credential.
# Replace it textually — YAML.dump treats "{{TONO_CLIENT_UUID}}" as a mapping.
def rewrite_vless_uuid_to_placeholder!(path)
  content = File.binread(path).force_encoding(Encoding::UTF_8)
  fail!("The private catalog source is not valid UTF-8.") unless content.valid_encoding?
  pattern = /^(\s*uuid:\s*)(?:["']#{TEST_VLESS_UUID}["']|#{TEST_VLESS_UUID})(\s*(?:\#.*)?)$/i
  fail!("The private catalog source must contain exactly one test UUID to replace.") unless
    content.scan(pattern).length == 1
  replaced = content.sub(pattern, "\\1#{CLIENT_UUID_PLACEHOLDER}\\2")
  fail!("The rewritten catalog source must carry exactly one per-account identity placeholder.") unless
    replaced.scan(CLIENT_UUID_PLACEHOLDER).length == 1
  temporary = "#{path}.placeholder-#{SecureRandom.hex(8)}"
  File.open(temporary, File::WRONLY | File::CREAT | File::EXCL, 0o600) do |file|
    file.write(replaced)
    file.flush
    file.fsync
  end
  File.rename(temporary, path)
ensure
  File.delete(temporary) if defined?(temporary) && temporary && File.exist?(temporary)
end

def verified_xray_binary(asset, temporary_directory)
  archive = File.join(temporary_directory, asset.fetch(:name))
  url = "https://github.com/XTLS/Xray-core/releases/download/#{XRAY_VERSION}/#{asset.fetch(:name)}"
  downloaded = system(
    "/usr/bin/curl",
    "--fail", "--location", "--silent", "--show-error",
    "--proto", "=https", "--tlsv1.2",
    "--output", archive,
    url,
  )
  fail!("Could not download the pinned official Xray release.") unless downloaded
  actual = Digest::SHA256.file(archive).hexdigest
  fail!("The pinned Xray archive failed SHA-256 verification.") unless actual == asset.fetch(:sha256)

  extracted = File.join(temporary_directory, "xray")
  File.open(extracted, File::WRONLY | File::CREAT | File::EXCL, 0o700) do |destination|
    Open3.popen3("/usr/bin/unzip", "-p", archive, "xray") do |stdin, stdout, stderr, wait|
      stdin.close
      IO.copy_stream(stdout, destination)
      detail = stderr.read
      fail!(detail.empty? ? "Could not extract the verified Xray binary." : detail.strip) unless wait.value.success?
    end
  end
  fail!("The verified Xray archive contained an empty binary.") unless File.size(extracted).positive?
  File.chmod(0o700, extracted)
  extracted
end

def verified_hysteria_binary(asset, temporary_directory)
  binary = File.join(temporary_directory, asset.fetch(:name))
  url = "https://github.com/apernet/hysteria/releases/download/app/#{HYSTERIA_VERSION}/#{asset.fetch(:name)}"
  downloaded = system(
    "/usr/bin/curl",
    "--fail", "--location", "--silent", "--show-error",
    "--proto", "=https", "--tlsv1.2",
    "--output", binary,
    url,
  )
  fail!("Could not download the pinned official hysteria release.") unless downloaded
  actual = Digest::SHA256.file(binary).hexdigest
  fail!("The pinned hysteria binary failed SHA-256 verification.") unless actual == asset.fetch(:sha256)
  fail!("The verified hysteria binary is empty.") unless File.size(binary).positive?
  File.chmod(0o700, binary)
  binary
end

def upload_artifact(ssh_target, local_path, remote_path, label: "Xray")
  success = system(
    "/usr/bin/scp", "-q", *SSH_OPTIONS,
    "--", local_path, "#{ssh_target}:#{remote_path}",
  )
  fail!("Could not upload the verified #{label} binary over SSH.") unless success
end

def remove_uploaded_artifact(ssh_target, remote_path)
  system(
    "/usr/bin/ssh", *SSH_OPTIONS, "--", ssh_target,
    "/bin/rm -f -- #{Shellwords.escape(remote_path)}",
    out: File::NULL,
    err: File::NULL,
  )
end

def verify_installation(repo_root, output_path, node_name, expected_ipv4)
  checks = [
    [File.join(repo_root, "tooling/scripts/test-multi-exit-policy.sh"), output_path],
    [
      File.join(repo_root, "tooling/scripts/test-isolated-data-plane.sh"),
      output_path,
      node_name,
      *([expected_ipv4].compact),
    ],
  ]
  checks.each do |command|
    fail!("Post-install verification failed: #{File.basename(command.first)}") unless system(*command)
  end
  rewrite_vless_uuid_to_placeholder!(output_path)
  publish = [RbConfig.ruby, File.join(repo_root, "tooling/scripts/publish-managed-catalog.rb"), "--dry-run", output_path]
  fail!("Post-install verification failed: #{File.basename(publish[1])}") unless system(*publish)
end

options = {
  port: 443,
  hy2: false,
  hy2_port: 443,
  hy2_sync_identities: false,
  target: nil,
  allow_unusable_servername: false,
  apply: false,
}
parser = OptionParser.new do |flags|
  flags.banner = <<~USAGE
    Usage: provision-reality-node.rb --ssh ALIAS --name NAME [options]

    Runs a read-only VPS preflight by default. --apply installs only after the
    plan succeeds, then performs an isolated authenticated Reality data-plane test.
    --hy2 is a separate complement: it adds Hysteria2 UDP beside an existing
    tono-xray TCP service and never stops or rewrites Reality. Default is TCP only.
    --hy2-sync-identities copies every VLESS UUID into hy2 HTTP auth on a node
    that already has tono-hy2; it does not reinstall hy2 or touch xray.
  USAGE
  flags.on("--ssh ALIAS", "SSH config alias or user@host (known host key required)") { |value| options[:ssh] = value }
  flags.on("--name NAME", "Unique managed node display name") { |value| options[:name] = value }
  flags.on("--server HOST", "Public IPv4/DNS endpoint; defaults to ssh -G hostname") { |value| options[:server] = value }
  flags.on("--expected-exit-ipv4 IP", "Require the final proxied egress to equal this IPv4") { |value| options[:expected_exit_ipv4] = value }
  flags.on("--servername HOST", "Reality front or hy2 certificate/SNI/masquerade host (default: #{DEFAULT_REALITY_TARGET})") { |value| options[:target] = value }
  flags.on("--allow-unusable-servername", "Install a front measured as unusable in the main market") { options[:allow_unusable_servername] = true }
  flags.on("--port PORT", Integer, "Reality TCP port (default: 443)") { |value| options[:port] = value }
  flags.on("--hy2", "Add Hysteria2 UDP beside existing Reality TCP; never the default") { options[:hy2] = true }
  flags.on("--hy2-port PORT", Integer, "Hysteria2 UDP port (default: 443)") { |value| options[:hy2_port] = value }
  flags.on("--hy2-sync-identities", "Copy every xray UUID into hy2 auth; never reinstalls hy2") { options[:hy2_sync_identities] = true }
  flags.on("--output PATH", "Private one-node YAML path (default: Tono Operations catalog.d)") { |value| options[:output] = value }
  flags.on("--apply", "Install, verify, and retain the node; publication remains a separate approval") { options[:apply] = true }
end

if $PROGRAM_NAME == __FILE__
begin
  parser.parse!(ARGV)
  fail!(parser.banner) unless ARGV.empty?
  ssh_target = valid_ssh_target!(options[:ssh])
  node_name = valid_node_name!(options[:name])
  fail!("--port must be between 1 and 65535.") unless (1..65_535).cover?(options[:port])
  fail!("--hy2-port must be between 1 and 65535.") unless (1..65_535).cover?(options[:hy2_port])
  pinned_target = pinned_reality_target(node_name, options[:server] && options[:server].to_s.strip.downcase)
  target = valid_hostname!(options[:target] || pinned_target || DEFAULT_REALITY_TARGET, "--servername")
  if pinned_target && target != pinned_target
    warn("warning: #{node_name} was verified in production on #{pinned_target}; installing #{target} instead.")
  end
  # The TLS 1.3 precheck below runs on the VPS and the data-plane test runs on
  # this machine, so neither ever stands where the customer does: a front that
  # cannot be reached from inside the main market passes both.
  if measured_unusable_front?(target) && !options[:allow_unusable_servername]
    fail!("#{target} was measured as unusable from inside the main market; #{DEFAULT_REALITY_TARGET} is " \
          "what the fleet fronts. See tooling/scripts/reality-fronts.json, and pass " \
          "--allow-unusable-servername to install it anyway.")
  end
  server = options[:server] ? valid_server!(options[:server]) : resolved_ssh_hostname(ssh_target)
  expected_exit_ipv4 = if options[:expected_exit_ipv4]
    value = valid_server!(options[:expected_exit_ipv4])
    begin
      address = IPAddr.new(value)
      fail!("--expected-exit-ipv4 must be an IPv4 address, not a hostname.") unless address.ipv4?
      address.to_s
    rescue IPAddr::InvalidAddressError
      fail!("--expected-exit-ipv4 must be an IPv4 address, not a hostname.")
    end
  end
  fail!("--hy2-sync-identities cannot be combined with a fresh --hy2 install.") if options[:hy2] && options[:hy2_sync_identities]

  repo_root = File.expand_path("../..", __dir__)
  hy2_script_path = File.join(repo_root, "tooling/scripts/remote/manage-tono-hy2-node.sh")
  hy2_script = File.binread(hy2_script_path)

  if options[:hy2_sync_identities]
    # Identity sync never writes a catalog source; skip the private YAML gate.
    result = run_remote(
      ssh_target,
      hy2_script,
      options[:apply] ? "sync-identities" : "sync-identities-dry-run",
      [],
    )
    fail!("tono-xray must stay running; refusing hy2 identity sync.") unless result["xrayUntouched"] == true
    if options[:apply]
      puts("Hy2 identity sync applied. xray pid #{result["xrayPid"]} unchanged. allowlist #{result["allowlist"]}.")
      fail!("hy2 HTTP auth did not accept a known xray UUID.") unless result["knownUuidAccepted"] == true
      fail!("hy2 HTTP auth accepted a random password.") unless result["randomRejected"] == true
    else
      puts("Hy2 identity dry-run: #{result["xrayClients"]} xray clients would be hashed into hy2 HTTP auth. xray pid #{result["xrayPid"]} unchanged.")
      puts("Re-run with --hy2-sync-identities --apply to write the allowlist and restart tono-hy2 only.")
    end
    exit(0)
  end

  slug = node_name.downcase.gsub(/[^a-z0-9]+/, "-").gsub(/\A-|-\z/, "")
  slug = "node-#{SecureRandom.hex(4)}" if slug.empty?
  output_name = options[:hy2] ? "#{slug}-hy2.yaml" : "#{slug}.yaml"
  default_output = File.join(
    Dir.home,
    "Library/Application Support/Tono/Operations/catalog.d",
    output_name,
  )
  output_path = private_output_path!(options[:output] || default_output)
  remote_script_path = File.join(repo_root, "tooling/scripts/remote/manage-tono-reality-node.sh")
  remote_script = File.binread(remote_script_path)

  if options[:hy2]
    preflight = run_remote(ssh_target, hy2_script, "preflight", [options[:hy2_port]])
    fail!("This VPS has no active tono-xray; install Reality TCP first, then pass --hy2.") unless preflight["xrayActive"]
    fail!("This VPS already has tono-hy2; use a reviewed rotation workflow.") if preflight["existingHy2"]
    fail!("The selected UDP port is already in use; tono-xray was not changed.") if preflight["udpPortInUse"]
    asset = HYSTERIA_ASSETS[preflight["arch"]]
    fail!("The VPS architecture is not supported by the pinned hysteria release.") unless asset

    puts("Read-only hy2 preflight passed for #{ssh_target}: #{preflight.fetch("os")} #{preflight.fetch("arch")}.")
    puts("Transport endpoint: #{server}:#{options[:hy2_port]}/udp beside existing Reality TCP #{options[:port]}.")
    puts("Plan: install pinned hysteria #{HYSTERIA_VERSION} as tono-hy2, keep tono-xray running, issue a pinned SAN cert for #{target}, and use the same host for SNI and masquerade.")
    puts("Firewall note: UFW is active; this tool will not alter firewall rules without separate approval.") if preflight["ufwActive"]
    unless options[:apply]
      puts("Dry run complete. Re-run with --hy2 --apply after reviewing the host and provider UDP rules.")
      exit(0)
    end
  else
    preflight = run_remote(ssh_target, remote_script, "preflight", [options[:port], target])
    fail!("The selected TCP port is already in use; no changes were made.") if preflight["portInUse"]
    fail!("This VPS already has a Tono Xray installation; use a reviewed rotation workflow.") if preflight["existingTono"]
    fail!("The selected Reality target failed TLS 1.3 verification from the VPS.") unless preflight["targetTLS13"]
    asset = XRAY_ASSETS[preflight["arch"]]
    fail!("The VPS architecture is not supported by the pinned release.") unless asset

    puts("Read-only preflight passed for #{ssh_target}: #{preflight.fetch("os")} #{preflight.fetch("arch")}, TCP #{options[:port]} free.")
    puts("Transport endpoint: #{server}:#{options[:port]}; Reality target: #{target}:443; expected final egress: #{expected_exit_ipv4 || "observe only"}.")
    puts("Plan: install pinned Xray #{XRAY_VERSION}, create an unprivileged Reality service, then test authenticated DNS/HTTPS/egress through #{node_name}.")
    puts("UDP remains closed. Pass --hy2 to add Hysteria2 beside Reality TCP.")
    puts("Firewall note: UFW is active; this tool will not alter firewall rules without separate approval.") if preflight["ufwActive"]
    unless options[:apply]
      puts("Dry run complete. Re-run with --apply after reviewing the host, target, endpoint, and firewall/provider rules.")
      exit(0)
    end
  end

  deployment = nil
  deployment_id = "#{Time.now.utc.strftime("%Y%m%dT%H%M%SZ")}-#{SecureRandom.hex(4)}"
  apply_started = false
  output_written = false
  remote_artifact = if options[:hy2]
    "/tmp/tono-hy2-artifact-#{SecureRandom.hex(12)}"
  else
    "/tmp/tono-xray-artifact-#{SecureRandom.hex(12)}"
  end
  begin
    if options[:hy2]
      Dir.mktmpdir("tono-hy2-") do |temporary_directory|
        File.chmod(0o700, temporary_directory)
        binary = verified_hysteria_binary(asset, temporary_directory)
        binary_sha256 = Digest::SHA256.file(binary).hexdigest
        upload_artifact(ssh_target, binary, remote_artifact, label: "hysteria")
        apply_started = true
        deployment = run_remote(
          ssh_target,
          hy2_script,
          "apply",
          [deployment_id, HYSTERIA_VERSION, remote_artifact, binary_sha256, options[:hy2_port], target],
        )
      ensure
        remove_uploaded_artifact(ssh_target, remote_artifact)
      end

      fail!("The VPS returned an invalid hy2 deployment identifier.") unless
        deployment["deploymentId"].to_s.match?(/\A[0-9]{8}T[0-9]{6}Z-[a-f0-9]{8}\z/)
      fail!("The VPS returned an invalid hy2 certificate fingerprint.") unless
        deployment["fingerprint"].to_s.match?(/\A(?:[0-9A-F]{2}:){31}[0-9A-F]{2}\z/)
      # A SHA-256 SPKI pin is canonical base64 of exactly 32 bytes (one pad).
      fail!("The VPS returned an invalid hy2 certificate public key pin.") unless
        deployment["certificatePublicKeySha256"].to_s.match?(/\A[A-Za-z0-9+\/]{42}[AEIMQUYcgkosw048]=\z/)
      fail!("The VPS did not confirm tono-xray was left running.") unless deployment["xrayUntouched"] == true

      document = {
        "proxies" => [{
          "name" => "#{node_name} · hy2",
          "type" => "hysteria2",
          "server" => server,
          "port" => options[:hy2_port],
          "password" => "{{TONO_CLIENT_UUID}}",
          "sni" => target,
          "fingerprint" => deployment.fetch("fingerprint").delete(":").downcase,
          "certificate-public-key-sha256" => deployment.fetch("certificatePublicKeySha256"),
          "skip-cert-verify" => false,
        }],
      }
      write_private_yaml(output_path, document)
      output_written = true
      puts("Hysteria2 complement installed. tono-xray was not stopped.")
      puts("Certificate fingerprint: #{deployment.fetch("fingerprint")}")
      puts("Private hy2 catalog source saved with mode 0600 at #{output_path}.")
      puts("The managed catalog was not published; publication requires a separate explicit approval.")
    else
      Dir.mktmpdir("tono-xray-") do |temporary_directory|
        File.chmod(0o700, temporary_directory)
        binary = verified_xray_binary(asset, temporary_directory)
        binary_sha256 = Digest::SHA256.file(binary).hexdigest
        upload_artifact(ssh_target, binary, remote_artifact)
        apply_started = true
        deployment = run_remote(
          ssh_target,
          remote_script,
          "apply",
          [deployment_id, XRAY_VERSION, remote_artifact, binary_sha256, options[:port], target],
        )
      ensure
        remove_uploaded_artifact(ssh_target, remote_artifact)
      end

      fail!("The VPS returned an invalid deployment identifier.") unless
        deployment["deploymentId"].to_s.match?(/\A[0-9]{8}T[0-9]{6}Z-[a-f0-9]{8}\z/)
      fail!("The VPS returned an invalid VLESS UUID.") unless
        deployment["uuid"].to_s.match?(/\A[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}\z/)
      fail!("The VPS returned an invalid Reality public key.") unless
        deployment["publicKey"].to_s.match?(/\A[A-Za-z0-9_-]{43}\z/)
      fail!("The VPS returned an invalid Reality short ID.") unless
        deployment["shortId"].to_s.match?(/\A[0-9a-f]{16}\z/)

      document = {
        "proxies" => [{
          "name" => node_name,
          "type" => "vless",
          "server" => server,
          "port" => options[:port],
          "uuid" => deployment.fetch("uuid"),
          "network" => "tcp",
          "tls" => true,
          "udp" => true,
          "servername" => target,
          "client-fingerprint" => "chrome",
          "flow" => "xtls-rprx-vision",
          "reality-opts" => {
            "public-key" => deployment.fetch("publicKey"),
            "short-id" => deployment.fetch("shortId"),
          },
        }],
      }
      write_private_yaml(output_path, document)
      output_written = true
      verify_installation(repo_root, output_path, node_name, expected_exit_ipv4)
      puts("Node installation and isolated authenticated data-plane verification passed.")
      puts("Private catalog source saved with mode 0600 at #{output_path}.")
      puts("The managed catalog was not published; publication requires a separate explicit approval.")
    end
  rescue StandardError, Interrupt => error
    if apply_started
      begin
        result = run_remote(
          ssh_target,
          options[:hy2] ? hy2_script : remote_script,
          "rollback",
          [deployment_id],
        )
        fail!("The VPS did not confirm rollback.") unless result["rolledBack"] == true
        File.delete(output_path) if output_written && File.exist?(output_path)
        warn("Verification failed; the new VPS service was rolled back and unpublished.")
      rescue StandardError => rollback_error
        warn("URGENT: automatic VPS rollback failed: #{rollback_error.message}")
        if output_written
          warn("The private catalog source was retained for recovery and was not published.")
        else
          warn("The remote deployment may need manual recovery; no catalog was published.")
        end
      end
    end
    raise error
  ensure
    deployment&.each_value do |value|
      value.replace("\0" * value.bytesize) if value.is_a?(String)
    end
  end
rescue ProvisionError, OptionParser::ParseError => error
  warn(error.message)
  exit(1)
end
end
