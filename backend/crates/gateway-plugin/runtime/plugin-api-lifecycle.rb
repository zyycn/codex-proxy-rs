require_relative '../../../../.github/scripts/release-metadata'

# 预检与发版从同一份已公开的正式版声明计算升级差异和剩余窗口
module PluginApiLifecycle
  RUNTIME = 'backend/crates/gateway-plugin/runtime'
  HOST = "#{RUNTIME}/plugin-host-compatibility.json"
  DEPRECATIONS = "#{RUNTIME}/plugin-api-deprecations.json"
  BREAKS = "#{RUNTIME}/plugin-api-breaks.json"
  WINDOW = 7

  # 只信上游已发布的 stable 通道和远端 tag 指向的提交，预发行和本机同名 tag 均不作基线
  def self.baseline(remote, upstream)
    index = YAML.safe_load(ReleaseMetadata.git('show', "#{upstream}:release/version.yaml"))
    stable = index.fetch('published').values.map { |channels| channels['stable'] }.compact
    version = stable.max_by { |value| ReleaseMetadata.sort_key(value) }
    raise 'Missing published stable plugin baseline' unless version
    version = ReleaseMetadata.release_version(version)
    raise "Invalid stable plugin baseline: #{version}" if ReleaseMetadata.prerelease?(version)

    ref = "refs/tags/v#{version}"
    refs = ReleaseMetadata.git('ls-remote', remote, ref, "#{ref}^{}").lines.to_h { |line| line.split.reverse }
    commit = refs["#{ref}^{}"] || refs[ref]
    raise "Missing remote plugin baseline #{ref}" unless commit
    unless ReleaseMetadata.git('merge-base', commit, upstream) == commit
      raise "Plugin baseline #{ref} is outside upstream history"
    end
    tagged = YAML.safe_load(ReleaseMetadata.git('show', "#{commit}:release/version.yaml"))
    raise "Plugin baseline #{ref} does not match its build version" unless tagged.fetch('version') == version
    [version, commit]
  end

  def self.contracts(host)
    raise 'Unexpected plugin host compatibility schema' unless host.fetch('schema_version') == 2
    result = { 'manifest' => host.fetch('manifest_schema_versions'), 'rpc' => host.fetch('protocol_versions') }
    host.fetch('capabilities').each do |entry|
      name = "capability.#{entry.fetch('capability')}"
      raise "Duplicate plugin contract: #{name}" if result.key?(name)
      result[name] = entry.fetch('versions')
    end
    result.each do |name, versions|
      unless versions.is_a?(Array) && !versions.empty? && versions.uniq == versions &&
             versions.all? { |n| n.is_a?(Integer) && n.positive? }
        raise "Invalid plugin versions: #{name}"
      end
    end
    result
  end

  def self.deprecations(entries)
    raise 'Expected a plugin deprecation list' unless entries.is_a?(Array)
    entries.each_with_object({}) do |entry, index|
      # Ruby 会将 4.0 与 4 判为相等，宿主清单只接受整数版号
      unless entry.fetch_values('version', 'replacement_version').all? { |n| n.is_a?(Integer) && n.positive? }
        raise 'Invalid deprecated plugin version or replacement'
      end
      key = ["capability.#{entry.fetch('capability')}", entry.fetch('version')]
      raise "Duplicate deprecation: #{key.join(' v')}" if index.key?(key)
      remaining = entry.fetch('remaining_releases')
      raise 'Invalid compatibility window' unless remaining.is_a?(Integer) && remaining >= 0
      raise 'Missing plugin migration instructions' if entry.fetch('migration').strip.empty?
      index[key] = entry
    end
  end

  # 对照上一正式版推导计数，允许同一标签重试，不允许手工提前清零或换掉已承诺的替代版本
  def self.count(entry, previous, release)
    before = previous || entry.merge('introduced_in' => nil, 'last_counted_in' => nil)
    left = before.fetch('remaining_releases')
    label = "#{entry.fetch('capability')} v#{entry.fetch('version')}"
    raise "#{label}: at least #{WINDOW} stable releases required" if !previous && left < WINDOW

    after = before.dup
    if !ReleaseMetadata.prerelease?(release) && before.fetch('last_counted_in') != release
      raise "#{label}: compatibility window complete; remove the old contract and adapter" if left.zero?
      after['remaining_releases'] -= 1 if before.fetch('introduced_in')
      after['introduced_in'] ||= release
      after['last_counted_in'] = release
    end
    unless [before, after].any? { |state| state.merge('migration' => entry['migration']) == entry }
      raise "#{label}: deprecation does not match the published window"
    end
    after.merge('migration' => entry['migration'])
  end

  def self.advance(entries, host, version, baseline:, previous_host:, previous_entries:, breaks:)
    release = ReleaseMetadata.release_version(version)
    supported = contracts(host)
    removed = contracts(previous_host).flat_map do |name, versions|
      (versions - supported.fetch(name, [])).map { |old| [name, old] }
    end
    current = deprecations(entries)
    previous = deprecations(previous_entries)
    previous.each do |key, entry|
      # 到期移除旧合同时也必须保留此前告知插件作者的迁移目标
      name, = key
      replacement = entry.fetch('replacement_version')
      unless supported.fetch(name, []).include?(replacement)
        raise "#{name}: published replacement v#{replacement} must remain available"
      end
      if removed.include?(key)
        left = entry.fetch('remaining_releases')
        raise "#{key.join(' v')}: #{left} promised stable releases remain" unless left.zero?
        removed.delete(key)
        current.delete(key)
      elsif !current.key?(key)
        raise "#{key.join(' v')}: published deprecation missing"
      end
    end

    # 破坏性声明只能授权指定基线的一次精确变更，不能覆盖尚在履行的兼容承诺
    raise 'Expected a plugin breaking change list' unless breaks.is_a?(Array)
    breaks.each do |change|
      next unless change.fetch('baseline') == baseline
      name = change.fetch('contract')
      old = change.fetch('version')
      replacement = change.fetch('replacement_version')
      versions = supported[name]
      available = versions ? replacement.is_a?(Integer) && versions.include?(replacement) : replacement.nil?
      unless old.is_a?(Integer) && removed.delete([name, old]) && available &&
             !change.fetch('reason').strip.empty? && !change.fetch('migration').strip.empty?
        raise "Invalid breaking change for #{name} v#{old} from #{baseline}"
      end
    end
    unless removed.empty?
      missing = removed.map { |key| key.join(' v') }.join(', ')
      raise "Undeclared plugin removal since v#{baseline}: #{missing}. Restore support or document the break in #{BREAKS}"
    end

    current.map do |key, entry|
      name, old = key
      replacement = entry.fetch('replacement_version')
      versions = supported.fetch(name, [])
      unless old != replacement && versions.include?(old) && versions.include?(replacement)
        raise "#{name}: both v#{old} and v#{replacement} must be available during migration"
      end
      count(entry, previous[key], release)
    end
  end

  def self.run(mode, version, remote, upstream)
    raise 'Expected --check or --write' unless %w[--check --write].include?(mode)
    stable, commit = baseline(remote, upstream)
    entries = JSON.parse(File.read(DEPRECATIONS))
    host = JSON.parse(File.read(HOST))
    # 首次包含破坏性变更清单的正式版建立基线，不追溯此前的接口移除
    tracked = !ReleaseMetadata.git('ls-tree', '--name-only', commit, '--', BREAKS).empty?
    previous_host = tracked ? JSON.parse(ReleaseMetadata.git('show', "#{commit}:#{HOST}")) : host
    updated = advance(entries, host, version,
                      baseline: stable, previous_host: previous_host,
                      previous_entries: JSON.parse(ReleaseMetadata.git('show', "#{commit}:#{DEPRECATIONS}")),
                      breaks: JSON.parse(File.read(BREAKS)))
    File.write(DEPRECATIONS, "#{JSON.pretty_generate(updated)}\n") if mode == '--write' && updated != entries
  end
end

if $PROGRAM_NAME == __FILE__
  begin
    raise 'usage: plugin-api-lifecycle.rb --check|--write VERSION REMOTE UPSTREAM' unless ARGV.length == 4
    PluginApiLifecycle.run(*ARGV)
  rescue StandardError => error
    warn "error: #{error.message}"
    exit 1
  end
end
