# frozen_string_literal: true

# Checks the workflows in .github/workflows against the rules for this
# repository's CI. Prints each break and exits 1 if there is one.
#
#   ruby .github/scripts/check-workflows.rb [directory]
#
# The rules:
#
#   - Every action and reusable workflow from another repository is pinned
#     to a full commit SHA, with its version in a comment after it.
#   - Every Robot App token is made with permission-* inputs, so it holds only
#     what its job uses.
#   - A job that reads a secret names an environment: `release` when it holds
#     the Robot App's key, `production` for everything else.
#   - A job that names an environment builds nothing: no install scripts, no
#     npm run, cargo or gradle. Building happens in a job with no secrets.
#   - A production job needs, directly or not, a job that runs
#     require-release-tag.sh, so only a release tag on main is deployed.
#   - A secret never reaches jq through --arg or --argjson.
#   - A job that calls a reusable workflow says what its token may do.
#   - Release assets are never replaced: no `gh release upload --clobber`.
#   - Every cargo build and test uses the lockfile as it is (--locked).

require 'yaml'

APP_KEY = 'GH_PRIVATE_KEY'
PINNED = /\A[\w.-]+\/[\w.\/-]+@[0-9a-f]{40}\z/
BUILDS = [
  [/\bnpm (ci|install|i)\b(?!.*--ignore-scripts)/, 'installs packages with their scripts'],
  [/\bnpm (run|test|exec)\b|\bnpx\b/, 'runs a package script'],
  [/\bcargo\b/, 'runs cargo'],
  [/\bgradlew?\b/, 'runs gradle']
].freeze

# The secrets named in the ${{ }} expressions of a workflow fragment.
def secrets_in(value)
  value.to_s.scan(/\$\{\{(.*?)\}\}/m).flatten
       .flat_map { |expression| expression.scan(/(?<![\w.])secrets\.([A-Za-z0-9_]+)/).flatten }
       .reject { |name| name == 'GITHUB_TOKEN' }
end

def environment_name(job)
  env = job['environment']
  env.is_a?(Hash) ? env['name'] : env
end

def steps(job)
  job['steps'] || []
end

def check_file(path, problems)
  text = File.read(path)
  name = File.basename(path)

  text.each_line.with_index(1) do |line, number|
    next unless (ref = line[/^\s*(?:-\s+)?uses:\s*([^\s#]+)/, 1])
    next if ref.start_with?('./', 'docker://')

    unless ref.match?(PINNED) && line.match?(/#\s*v\d/)
      problems << "#{name}:#{number}: #{ref} is not pinned to a commit with its version in a comment"
    end
  end

  workflow = YAML.safe_load(text, aliases: false) || {}
  jobs = workflow['jobs'] || {}
  releasing = jobs.select { |_, job| steps(job).any? { |s| s['run'].to_s.include?('require-release-tag.sh') } }.keys

  jobs.each do |id, job|
    where = "#{name}: job #{id}"
    environment = environment_name(job)
    secrets = secrets_in(job.to_yaml)

    if job['uses'] && !job['permissions']
      problems << "#{where} calls a reusable workflow without saying what its token may do"
    end

    unless secrets.empty?
      wanted = secrets.include?(APP_KEY) ? 'release' : 'production'
      if environment != wanted
        problems << "#{where} reads #{secrets.uniq.join(', ')} and names environment #{environment.inspect}, not #{wanted.inspect}"
      end
    end

    if environment == 'production' && !needs_any(jobs, id, releasing)
      problems << "#{where} deploys without first running require-release-tag.sh"
    end

    steps(job).each_with_index do |step, index|
      label = "#{where}, step #{step['name'] || step['uses'] || index + 1}"
      # Continued lines are read as the one command they are.
      run = step['run'].to_s.gsub(/\\\n/, ' ')

      if step['uses'].to_s.start_with?('actions/create-github-app-token@') &&
         (step['with'] || {}).keys.none? { |key| key.start_with?('permission-') }
        problems << "#{label} makes a Robot App token with every permission the App has"
      end

      if environment
        BUILDS.each do |pattern, what|
          problems << "#{label} #{what} in a job that holds secrets" if run.match?(pattern)
        end
      end

      if run.match?(/\bjq\b[^\n]*--arg/) && !secrets_in((step['env'] || {}).to_yaml).empty?
        problems << "#{label} hands a secret to jq on its command line"
      end

      problems << "#{label} replaces release assets (--clobber)" if run.match?(/gh release upload[^\n]*--clobber/)

      run.scan(/\bcargo (?:build|test)\b[^\n]*/) do |command|
        problems << "#{label} runs `#{command.strip}` without --locked" unless command.include?('--locked')
      end
    end
  end
end

# Whether job `id` needs, directly or through other jobs, one of `targets`.
def needs_any(jobs, id, targets, seen = [])
  return false if seen.include?(id)

  Array(jobs.dig(id, 'needs')).any? do |need|
    targets.include?(need) || needs_any(jobs, need, targets, seen + [id])
  end
end

directory = ARGV[0] || File.join(__dir__, '..', 'workflows')
files = Dir.glob(File.join(directory, '*.{yml,yaml}')).sort
abort "No workflows in #{directory}" if files.empty?

problems = []
files.each { |path| check_file(path, problems) }

if problems.empty?
  puts "#{files.size} workflows follow the rules."
else
  puts problems
  exit 1
end
