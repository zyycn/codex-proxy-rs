# 只核对仓库技能的入口和引用，任务是否命中由用户意图决定
require 'yaml'

root = '.agents/skills'
entries = Dir.glob("#{root}/*/").map { |dir| "#{dir}SKILL.md" }
routes = File.read('AGENTS.md').scan(%r{\]\((\.agents/skills/[^/()]+/SKILL\.md)\)}).flatten
abort "AGENTS.md: missing skill links: #{entries - routes}" unless (entries - routes).empty?
abort "AGENTS.md: unknown skill links: #{routes - entries}" unless (routes - entries).empty?

entries.each do |entry|
  dir = File.dirname(entry)
  name = File.basename(dir)
  header = File.read(entry)[/\A---\r?\n(.*?)^---\s*$/m, 1]
  abort "#{entry}: expected name: #{name}" unless header && YAML.safe_load(header).fetch('name') == name

  config = "#{dir}/agents/openai.yaml"
  prompt = YAML.safe_load(File.read(config)).fetch('interface').fetch('default_prompt')
  abort "#{config}: default_prompt must reference $#{name}" unless prompt.scan(/\$[\w-]+/).include?("$#{name}")
end

# 只跟随技能目录内的 Markdown 链接，CI 无需检出独立子模块
pending = entries.map { |entry| File.expand_path(entry) }
prefix = File.expand_path(root) + '/'
visited = {}
until pending.empty?
  path = pending.pop
  next if visited[path]

  visited[path] = true
  File.read(path).scan(%r{\]\(([^()#\s:]+\.md)(?:#[^)]*)?\)}) do |link,|
    target = File.expand_path(link, File.dirname(path))
    next unless target.start_with?(prefix)

    abort "#{path}: missing #{link}" unless File.file?(target)
    pending << target
  end
end

unused = Dir.glob("#{prefix}*/references/**/*.md") - visited.keys
abort "Unreachable skill references: #{unused}" unless unused.empty?
