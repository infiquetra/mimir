#!/usr/bin/env ruby
# Offline contracts for the Windows and Linux release. Never runs its commands.
require "json"
require "open3"
require "tmpdir"
require "yaml"

ROOT = File.expand_path("../..", __dir__)

def check(condition, message)
  abort "vardis release workflow: #{message}" unless condition
end

workflow = YAML.safe_load(File.read("#{ROOT}/.github/workflows/release.yml"), aliases: true)
check(workflow.fetch("on").keys == ["workflow_dispatch"], "manual dispatch only")
inputs = workflow.dig("on", "workflow_dispatch", "inputs")
check(inputs.dig("mode", "default") == "dry-run" &&
      inputs.dig("mode", "options") == %w[dry-run draft-release], "dry run must be the default")
check(workflow["permissions"] == { "contents" => "read" }, "read-only by default")

jobs = workflow.fetch("jobs")
check(jobs.keys.sort == %w[check-linux check-windows draft linux validate windows windows-program], "unexpected job")
jobs.each do |name, job|
  steps = job.fetch("steps")
  check(job.key?("permissions") == (name == "draft"), "only the draft may write")
  check(!job.to_s.include?("secrets."), "#{name} must not receive secrets")
  steps.each do |step|
    if step["uses"]
      check(step["uses"].match?(%r{\Aactions/(checkout|upload-artifact|download-artifact)@[0-9a-f]{40}\z}),
            "only immutable checkout and artifact actions allowed")
      if step["uses"].start_with?("actions/checkout@")
        check(step["with"] == { "ref" => "${{ github.sha }}", "fetch-depth" => 0, "persist-credentials" => false },
              "never check out a user-supplied ref")
      elsif step["uses"].start_with?("actions/download-artifact@")
        check(step.dig("with", "digest-mismatch") == "error", "refuse a changed file")
      end
    else
      script = step.fetch("run")
      check(!script.include?("${{") && !script.include?("set -x"), "unsafe interpolation or tracing")
      check(name == "draft" || !script.match?(/gh release|git push/), "only the draft job may touch releases")
      next if step["shell"]

      _, error, status = Open3.capture3("bash", "-n", "-c", script)
      check(status.success?, "#{name} shell syntax: #{error}")
    end
  end
end

first = jobs.dig("validate", "steps", 0, "run")
['refs/heads/main', '"$PROTECTED" == true', '"$REVIEWED" == "$GITHUB_SHA"'].each do |rule|
  check(first.include?(rule), "missing rule: #{rule}")
end
check(jobs["linux"]["needs"] == "validate" && jobs["windows-program"]["needs"] == "validate", "validate first")
draft = jobs.fetch("draft")
check(draft["needs"].sort == %w[check-linux check-windows], "never draft untested downloads")
check(draft["if"] == "inputs.mode == 'draft-release' && github.run_attempt == '1'", "a draft needs a fresh request")
check(draft["permissions"] == { "contents" => "write", "actions" => "read" }, "draft permissions")
create = draft["steps"].last["run"]
check(create.include?("gh release create") && create.include?("--draft") && !draft.to_s.match?(/release (edit|delete)|--draft=false/),
      "a release may only be created as a draft")

# The Mac download must come from a finished notarized run of the same commit.
mac = draft["steps"].map { |step| step["run"].to_s }.find { |script| script.include?("MAC_RUN") }
rule = mac[/jq -e --arg sha "\$GITHUB_SHA" '([^']+)'/, 1]
good = { path: ".github/workflows/macos-release.yml", head_sha: "a", event: "workflow_dispatch", conclusion: "success" }
accepts = lambda do |run|
  Open3.capture3("jq", "-e", "--arg", "sha", "a", rule, stdin_data: JSON.generate(run)).last.success?
end
check(accepts.call(good), "a finished Mac run")
[{ path: ".github/workflows/ci.yml" }, { head_sha: "b" }, { event: "push" }, { conclusion: "failure" }].each do |bad|
  check(!accepts.call(good.merge(bad)), "accepted a wrong Mac run: #{bad}")
end

# Release text: every download is described, listed and unchanged.
Dir.mktmpdir do |dir|
  notes = -> { Open3.capture3("python3", "#{ROOT}/scripts/release-notes.py", "vardis-v1.2.3", dir) }
  File.write("#{dir}/Vardis-1.2.3-windows-x64-setup.exe", "x")
  File.write("#{dir}/SHA256SUMS", "#{"0" * 64}  Vardis-1.2.3-windows-x64-setup.exe\n")
  text, error, status = notes.call
  check(status.success? && text.include?("Windows 10 or 11") && !text.include?("Steam Deck"), "release text: #{error}")
  File.write("#{dir}/extra.exe", "x")
  check(!notes.call.last.success?, "accepted an unknown download")
end
puts "vardis release workflow contracts passed"
