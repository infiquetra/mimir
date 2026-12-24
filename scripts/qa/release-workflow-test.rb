#!/usr/bin/env ruby
# Offline contracts only. Never run workflow commands or use real release credentials.
require "json"
require "open3"
require "yaml"

def check(condition, message)
  abort "packaged_demo release workflow: #{message}" unless condition
end

def in_order(steps, *markers)
  script = steps.map { |step| step["run"] || step["uses"] }.join("\n")
  markers.each do |marker|
    _, match, script = script.partition(marker)
    check(!match.empty?, "missing or out of order: #{marker}")
  end
end

# Test the exact jq predicates with synthetic public metadata. Supply the
# filters as data to jq without evaluating the enclosing shell or using gh.
def accepts(filter, input, *options)
  output, error, result = Open3.capture3("jq", "-er", *options, filter,
                                         stdin_data: JSON.generate(input))
  check([0, 1, 4].include?(result.exitstatus), error)
  result.success? && !output.empty?
end

path = File.expand_path("../../.github/workflows/macos-release.yml", __dir__)
workflow = YAML.safe_load(File.read(path), aliases: true)
check(workflow.fetch("on").keys == ["workflow_dispatch"], "manual dispatch only")
inputs = workflow.dig("on", "workflow_dispatch", "inputs")
check(inputs.keys.sort == %w[commit mode tag] && inputs.values.all? { |v| v["required"] },
      "require explicit version and reviewed commit")
check(inputs.dig("mode", "default") == "dry-run" &&
      inputs.dig("mode", "options") == %w[dry-run notarized-candidate], "dry run must be the default")
check(workflow["permissions"] == { "contents" => "read" }, "read-only workflow")
check(workflow["env"] == { "TAG" => "${{ inputs.tag }}" }, "unexpected workflow environment")

jobs = workflow.fetch("jobs")
check(jobs.keys.sort == %w[build notarize preflight sign], "unexpected release job")
jobs.each do |name, job|
  steps = job.fetch("steps")
  if name != "build"
    check(job["if"] == "inputs.mode == 'notarized-candidate' && github.run_attempt == '1'",
          "#{name} requires fresh opt-in")
  end
  unless name == "preflight"
    check(job["runs-on"] == "macos-15", "use Apple silicon")
    checkout = steps.find { |step| step["uses"].to_s.start_with?("actions/checkout@") }
    check(checkout["with"] == { "ref" => "${{ github.sha }}", "fetch-depth" => 0,
                               "persist-credentials" => false }, "never check out a user-supplied ref")
    in_order(steps, "actions/checkout@", 'git rev-parse HEAD', 'validate-tag "$TAG"', "refs/tags/$TAG")
  end
  steps.each do |step|
    if step["uses"]
      check(step["uses"].match?(%r{\Aactions/(checkout|upload-artifact|download-artifact)@[0-9a-f]{40}\z}),
            "only immutable checkout and artifact actions allowed")
    else
      script = step.fetch("run")
      check(!script.include?("${{") && !script.match?(/gh release|git push|brew (tap|bump)|set -x/),
            "unsafe interpolation, tracing or publishing")
      _, error, status = Open3.capture3("bash", "-n", "-c", script)
      check(status.success?, "#{name} shell syntax: #{error}")
    end
  end
end

build = jobs.fetch("build")
preflight = jobs.fetch("preflight")
check(!build.key?("permissions") && preflight["permissions"] == { "actions" => "read" },
      "unexpected build or preflight permissions")
check([build, preflight].none? { |j| j.key?("environment") || j.to_s.include?("secrets.") },
      "build and preflight must not receive signing credentials")
in_order(build["steps"], 'refs/heads/main', '"$PROTECTED" == true', '"$REVIEWED" == "$GITHUB_SHA"',
         "actions/checkout@", 'build "$TAG"', 'check "$TAG"', "shasum -a 256", "actions/upload-artifact@")
check(preflight["needs"] == "build", "preflight requires a verified build")
rules, branches = preflight["steps"].first.fetch("run").scan(/jq -er? '([^']+)'/).flatten
review = { type: "required_reviewers", prevent_self_review: true, reviewers: [{ type: "User" }] }
gate = { id: 1, deployment_branch_policy: { custom_branch_policies: true }, protection_rules: [review] }
check(accepts(rules, gate), "configured review gate")
check(accepts(rules, gate.merge(protection_rules: [review.merge(prevent_self_review: false)])),
      "the owner may approve their own release")
check(!accepts(rules, gate.merge(deployment_branch_policy: nil)), "unrestricted environment")
[[], [review.merge(reviewers: [])]].each do |bad|
  check(!accepts(rules, gate.merge(protection_rules: bad)), "incomplete reviewer protection")
end
policy = { total_count: 1, branch_policies: [{ name: "main", type: "branch" }] }
check(accepts(branches, policy) && !accepts(branches, policy.merge(total_count: 2)) &&
      !accepts(branches, policy.merge(branch_policies: [{ name: "main", type: "tag" }])),
      "only the main branch may deploy")

[["sign", "signing", "build", "DEVELOPER_ID_"],
 ["notarize", "notarization", "sign", "APP_STORE_CONNECT_"]].each do |name, gate_name, source, prefix|
  job = jobs.fetch(name)
  steps = job["steps"]
  check(job["needs"].sort == ["preflight", source].sort &&
        job["environment"] == "vardis-macos-#{gate_name}" &&
        job.dig("env", "GATE_ID") == "${{ needs.preflight.outputs.#{gate_name} }}", "#{name} gate")
  check(job["permissions"] == { "actions" => "read", "contents" => "read" }, "#{name} permissions")
  check(job.dig("env", "EXPECTED_SHA256") == "${{ needs.#{source}.outputs.sha256 }}", "upstream digest")
  download = steps.find { |step| step["uses"].to_s.start_with?("actions/download-artifact@") }
  check(download.dig("with", "artifact-ids") == "${{ needs.#{source}.outputs.artifact }}" &&
        download.dig("with", "digest-mismatch") == "error", "require the upstream artifact")
  sensitive = steps.select { |step| step.to_s.include?("secrets.") }
  check(sensitive.size == 1 && sensitive.first["env"].values.all? { |v| v.start_with?("${{ secrets.#{prefix}") },
        "#{name} credentials must be scoped to one step")
  in_order(steps, '/approvals', "actions/checkout@", "actions/download-artifact@", 'shasum -a 256 -c -',
           sensitive.first["run"])
end

approval = jobs.dig("sign", "steps", 0, "run")[/--argjson gate "\$GATE_ID" '([^']+)'/, 1]
check(jobs.dig("sign", "steps", 0) == jobs.dig("notarize", "steps", 0), "both gates must check review history")
options = %w[--argjson gate 1]
good = { state: "approved", user: { id: 20, type: "User" }, environments: [{ id: 1 }] }
check(accepts(approval, [good], *options), "recorded approval")
[[], [good.merge(state: "rejected")], [good.merge(user: { id: 20, type: "Bot" })],
 [good.merge(environments: [{ id: 2 }])], [good.merge(environments: [{ id: 1 }, { id: 2 }])]].each do |bad|
  check(!accepts(approval, bad, *options), "missing, rejected, automated, wrong or combined approval")
end

in_order(jobs.dig("sign", "steps"), "codesign --force --options runtime --timestamp",
         'image "$TAG"', 'codesign --force --timestamp', "shasum -a 256", "actions/upload-artifact@")
in_order(jobs.dig("notarize", "steps"), "notarytool submit", "--wait", '.status == "Accepted"',
         "stapler staple", "stapler validate", "spctl --assess --type execute", 'finalize "$TAG"',
         'check "$TAG"', "shasum -a 256", "actions/upload-artifact@")
puts "packaged_demo release workflow contracts passed"
