#!/usr/bin/env ruby
# frozen_string_literal: true

# GitHub Actions workflow 的结构门禁。
#
# 为什么需要它：2026-11-03 的退役提交把 `.github/workflows/ci.yml` 的头部
# （name / on / permissions / concurrency / env / jobs / 第一个 job 的 steps）
# 整段删掉了，文件因此变成一个顶层数组。GitHub 会把它判为无效 workflow、不产生
# 任何 run；而本地 `ci-local.sh` 只跑步骤子集，看不见"没有 CI"这件事。
# 同一批改动还在 `run:` 块里留下了空名单的 `for test in \` + `do`（bash 语法错误）、
# 把多条 `cargo test` 用行尾反斜杠拼成一条（cargo 报 unexpected argument）、
# 以及指向已删除测试目标/脚本的命令。
#
# 这里检查的是**可机械判定**的性质：
#   1. 顶层必须是 mapping，且含 `on:` 与 `jobs:`（GitHub 的硬要求）；
#   2. 每个 job 有 `runs-on` 与非空 `steps`；
#   3. 每个 bash `run:` 块能通过 `bash -n`；
#   4. 同一条逻辑命令里不出现两次 `cargo test`（退役提交留下的拼接错误）；
#   5. `cargo test -p <包> --test <目标>` 的 `<包>/tests/<目标>.rs` 存在；
#   6. `run:` 里引用的 `scripts/...` 路径存在。
#
# 用法：
#   ruby scripts/check-workflow.rb
#   ruby scripts/check-workflow.rb path/to/ci.yml --root path/to/repo
#
# 退出码：0 = 通过；1 = 有任何一条不满足（逐条打印原因）。

require "open3"
require "tempfile"
require "yaml"

ROOT = File.expand_path("..", __dir__)

def fail_with(message)
  warn "[FAIL] #{message}"
  exit 1
end

# YAML 1.1 会把裸 `on` 解析成布尔 true；GitHub 用 YAML 1.2。两种都认。
def has_on?(document)
  document.key?("on") || document.key?(true)
end

def load_workflow(path)
  fail_with("#{path} 不存在") unless File.file?(path)
  document = YAML.load_file(path)
  unless document.is_a?(Hash)
    fail_with(
      "#{path} 顶层必须是 mapping（现在是 #{document.class}）。" \
      "缺 name/on/jobs 的 workflow 会被 GitHub 判为无效、不产生任何 run"
    )
  end
  fail_with("#{path} 缺少顶层 on:（GitHub 不会为该 workflow 触发任何事件）") unless has_on?(document)
  fail_with("#{path} 缺少顶层 jobs:") unless document.key?("jobs")
  jobs = document["jobs"]
  fail_with("#{path} 的 jobs 必须是非空 mapping") unless jobs.is_a?(Hash) && !jobs.empty?

  jobs.each do |job_name, job|
    fail_with("#{path} 的 jobs.#{job_name} 必须是 mapping") unless job.is_a?(Hash)
    fail_with("#{path} 的 jobs.#{job_name} 缺少 runs-on") unless job.key?("runs-on")
    steps = job["steps"]
    unless steps.is_a?(Array) && !steps.empty?
      fail_with("#{path} 的 jobs.#{job_name}.steps 必须是非空数组")
    end
    steps.each_with_index do |step, index|
      fail_with("#{path} 的 jobs.#{job_name}.steps[#{index}] 必须是 mapping") unless step.is_a?(Hash)
      next unless step.key?("run")

      run = step["run"]
      unless run.is_a?(String) && !run.strip.empty?
        fail_with("#{path} 的 jobs.#{job_name}.steps[#{index}].run 必须是非空字符串")
      end
    end
  end

  document
end

def bash_run_blocks(document)
  blocks = []
  document.fetch("jobs").each do |job_name, job|
    job.fetch("steps").each_with_index do |step, index|
      run = step["run"]
      next unless run.is_a?(String)

      shell = step["shell"]
      next if shell.is_a?(String) && !shell.include?("bash")

      label = step["name"] || "steps[#{index}]"
      blocks << ["#{job_name} / #{label}", run]
    end
  end
  blocks
end

# 把行尾反斜杠续行折成逻辑行；只去掉“整行注释”，因为 bash 里 `#` 只有在
# 词首才是注释，直接按字符截断会误删 `foo # bar` 里的参数。
def logical_lines(run)
  lines = []
  current = +""
  run.each_line do |raw|
    line = raw.chomp
    if current.empty? && line.lstrip.start_with?("#")
      next
    end
    if line.end_with?("\\")
      current << line[0...-1] << " "
    else
      lines << (current + line)
      current = +""
    end
  end
  lines << current unless current.empty?
  lines
end

def package_dirs(root)
  manifests = Dir.glob(File.join(root, "{crates,plugins,apps}/*/Cargo.toml"))
  root_manifest = File.join(root, "Cargo.toml")
  manifests << root_manifest if File.file?(root_manifest)
  manifests.each_with_object({}) do |manifest, dirs|
    content = File.read(manifest)
    name = content[/^\s*name\s*=\s*"([^"]+)"/, 1]
    dirs[name] = File.dirname(manifest) if name
  end
end

def test_target_exists?(root, package, target)
  dirs = package_dirs(root)
  dir = dirs[package]
  return false unless dir

  File.file?(File.join(dir, "tests", "#{target}.rs")) ||
    File.directory?(File.join(dir, "tests", target))
end

def lint_shell(blocks)
  blocks.each do |label, run|
    Tempfile.create(["workflow-step", ".sh"]) do |file|
      file.write(run)
      file.flush
      _out, err, status = Open3.capture3("bash", "-n", file.path)
      unless status.success?
        fail_with("#{label} 的 run 块不是合法 bash：#{err.strip.lines.last&.strip}")
      end
    end
  end
end

def lint_logical_lines(blocks)
  blocks.each do |label, run|
    logical_lines(run).each do |line|
      if line.scan(/cargo\s+test\b/).length > 1
        fail_with(
          "#{label} 的同一条逻辑命令里出现了多次 `cargo test`：" \
          "行尾反斜杠把多条命令拼成了一条（cargo 会把后半截当测试过滤词）。行：#{line.strip[0, 160]}"
        )
      end
    end
  end
end

def lint_test_targets(blocks, root)
  dirs = package_dirs(root)
  blocks.each do |label, run|
    logical_lines(run).each do |line|
      line.scan(/cargo\s+test\b([^|;&]*)/) do |match|
        args = match.first
        package = args[/-p\s+(\S+)/, 1]
        next unless package

        unless dirs.key?(package)
          fail_with("#{label} 引用了未知的包 `#{package}`（cargo test -p）")
        end
        args.scan(/--test\s+(\S+)/) do |target_match|
          target = target_match.first
          unless test_target_exists?(root, package, target)
            fail_with(
              "#{label} 引用了不存在的测试目标 `#{package}` 的 `--test #{target}`：" \
              "#{package_dirs(root)[package]}/tests/#{target}.rs 不存在"
            )
          end
        end
      end
    end
  end
end

def lint_script_refs(blocks, root)
  blocks.each do |label, run|
    logical_lines(run).each do |line|
      line.scan(%r{(?:\./)?(scripts/[A-Za-z0-9_.\-]+)}) do |match|
        path = match.first
        next if File.exist?(File.join(root, path))

        fail_with("#{label} 引用了不存在的脚本 `#{path}`")
      end
    end
  end
end

def main
  args = ARGV.dup
  root = ROOT
  if (index = args.index("--root"))
    value = args.delete_at(index + 1)
    fail_with("--root 需要一个目录参数") if value.nil?
    root = File.expand_path(value)
    args.delete_at(index)
  end
  path = args.shift || File.join(root, ".github/workflows/ci.yml")
  fail_with("多余的参数：#{args.join(' ')}") unless args.empty?

  document = load_workflow(path)
  blocks = bash_run_blocks(document)
  fail_with("#{path} 里没有任何 bash run 块") if blocks.empty?

  lint_shell(blocks)
  lint_logical_lines(blocks)
  lint_test_targets(blocks, root)
  lint_script_refs(blocks, root)

  puts "[ok] workflow 结构 / bash 语法 / 测试目标 / 脚本引用（#{document.fetch('jobs').size} 个 job，#{blocks.size} 个 bash 步骤）"
end

main if $PROGRAM_NAME == __FILE__
