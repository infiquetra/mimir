#!/usr/bin/env ruby
# Offline contract for compiled dependencies. No hosted runner or cache access.
require "yaml"

def check(condition, message)
  abort "Vardis CI cache: #{message}" unless condition
end

path = File.expand_path("../../.github/workflows/ci.yml", __dir__)
jobs = YAML.safe_load(File.read(path), aliases: true).fetch("jobs")
allowed = %w[debug release].product(%w[.fingerprint build deps]).map do |profile, dir|
  "target/#{profile}/#{dir}"
end
jobs.each do |job, config|
  steps = config.fetch("steps")
  restore = steps.find { |step| step["id"] == "deps" }
  prune, save = steps.last(2)
  check(restore && restore["uses"].match?(%r{\Aactions/cache/restore@[a-f0-9]{40}\z}), "#{job} restore")
  check(save["uses"] == restore["uses"].sub("/restore@", "/save@"), "#{job} save")
  check(restore.dig("with", "path").lines.map(&:strip).sort == allowed.sort &&
        save.dig("with", "path") == restore.dig("with", "path"), "#{job} dependency paths")
  %w[runner.os runner.arch steps.image.outputs.id github.job Cargo.toml Cargo.lock rust-toolchain.toml ci.yml].each do |input|
    check(restore.dig("with", "key").include?(input), "#{job} cache key omits #{input}")
  end
  guard = prune.fetch("if").split(" && ")
  ["github.event_name == 'push'", "github.ref == 'refs/heads/main'", "github.ref_protected"].each do |rule|
    check(guard.include?(rule), "#{job} unguarded write")
  end
  check(save["if"] == "steps.prune.outcome == 'success'", "#{job} must prune before saving")
  check(prune["run"].lines.map(&:strip) == ["cargo clean --locked -p mimir",
                                             "cargo clean --locked -p mimir --release"],
        "#{job} must remove both debug and release workspace products")
end
puts "Vardis CI cache contracts passed"
