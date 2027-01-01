# 发行包只携带迁移摘要和结构差量，SQL 在隔离的构建库执行
require 'digest'
require 'json'
require 'open3'

module MigrationManifest
  ROOT = 'backend/migrations'
  CATALOG = 'backend/crates/gateway-store/src/postgres/migrations/catalog.sql'
  IMAGE = 'postgres:18-bookworm@sha256:194e55feb2597b1465dbee81cc9fd8d204566cd2eb42c8d22fd6c931a38781b1'

  def self.build(release)
    catalog = File.read(CATALOG)
    sql = +<<~SQL
      CREATE TABLE _sqlx_migrations (
        version bigint PRIMARY KEY, description text NOT NULL, installed_on timestamptz NOT NULL DEFAULT now(),
        success boolean NOT NULL, checksum bytea NOT NULL, execution_time bigint NOT NULL
      );
      PREPARE cpr_catalog(text[]) AS SELECT 'catalog:' || (#{catalog})::text;
    SQL
    files = Dir["#{ROOT}/*.sql"].sort
    steps = files.each_with_index.map do |path, index|
      version = index + 1
      raise "Unexpected migration #{path}" unless path.start_with?(format('%s/%04d_', ROOT, version))
      source = File.read(path)
      checksum = Digest::SHA384.hexdigest(source)
      description = File.basename(path, '.sql').split('_').drop(1).join(' ').gsub("'", "''")
      sql << <<~SQL
        BEGIN;
        #{source}
        INSERT INTO _sqlx_migrations(version, description, success, checksum, execution_time)
        VALUES (#{version}, '#{description}', true, decode('#{checksum}', 'hex'), 0);
        COMMIT;
        EXECUTE cpr_catalog(NULL);
      SQL
      { version: version, checksum: checksum }
    end

    snapshots = replay(sql)
    raise 'Incomplete migration replay' unless !steps.empty? && steps.length == snapshots.length
    repairs = repair_rules
    previous = {}
    steps.zip(snapshots).each do |step, current|
      changes = {}
      (previous.keys | current.keys).sort.each do |key|
        changes[key] = current[key] unless previous[key] == current[key]
      end
      step[:changes] = changes
      if (rule = repairs.delete(step[:version]))
        key = rule[:object]
        raise "Unexpected repair baseline for #{key}" unless previous[key] == rule[:expected]
        step[:repair] = rule
      end
      previous = current
    end
    raise 'Missing repair target' unless repairs.empty?
    manifest = JSON.generate(schema_version: 1, release_sha256: Digest::SHA256.file(release).hexdigest,
                             target: steps.length, steps: steps)
    raise 'Migration manifest exceeds 1 MiB' if manifest.bytesize > 1024 * 1024
    manifest
  end

  def self.repair_rules
    Dir["#{ROOT}/repairs/*.sql"].sort.each_with_object({}) do |path, rules|
      number = File.basename(path).split('_').first.to_i
      header = File.open(path, &:readline).chomp
      match = /\A-- cpr:repair ([a-z0-9_]+) ([0-9a-f]{64}) ([0-9a-f]{64})\z/.match(header)
      raise "Invalid repair #{path}" unless match && match[1].bytesize <= 63 && match[2] != match[3] && !rules.key?(number)
      rules[number] = { object: match[1], observed: match[2], expected: match[3] }
    end
  end

  def self.replay(sql)
    command = <<~'SH'
      db=$(mktemp -d)
      initdb -D "$db" -A trust --encoding=UTF8 --locale=C >/dev/null
      pg_ctl -D "$db" -o "-F -k $db -c listen_addresses=''" -w start >/dev/null
      exec psql -XqAt -h "$db" -v ON_ERROR_STOP=1 -d postgres
    SH
    result, status = Open3.capture2('docker', 'run', '--rm', '-i', '--network', 'none', '--user', 'postgres',
                                   '--entrypoint', 'bash', IMAGE, '-ec', command, stdin_data: sql)
    raise 'Migration replay failed' unless status.success?
    result.lines.grep(/^catalog:/).map { |line| JSON.parse(line.delete_prefix('catalog:')) }
  end
end
