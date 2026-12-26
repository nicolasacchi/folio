# Runs Library::ArticleExtraction in a process of its own. The parser copies
# what a page leaves open into each paragraph after it, so a few kilobytes can
# be made to fill any memory, inside one call that no Timeout interrupts. There
# it hits the limits of that process, and the worker and the website, which share
# theirs, go on. (The program itself sets the limit for memory.)
module Library::ArticleProcess
  # The process died, or was stopped, or its answer is none.
  class Failed < StandardError; end

  PROGRAM = Rails.root.join("script/extract_article.rb").to_s.freeze
  # Seconds of work, and of waiting: a busy machine is slow, not to blame.
  CPU_LIMIT = 30
  TIME_LIMIT = 120
  # Of the answer, which this process has to hold.
  MAX_ANSWER = 10.megabytes

  LIMITS = { pgroup: true, rlimit_cpu: CPU_LIMIT, rlimit_core: 0, rlimit_fsize: MAX_ANSWER }.freeze

  module_function

  # The answer as a Hash with String keys, or nil when there is no article.
  # page: the Library::Fetcher::Response with the HTML.
  def call(page)
    with_files do |input, output, errors|
      input << { url: page.url, charset: page.charset }.to_json << "\n" << page.body
      input.rewind
      status = run(input, output, errors)
      unless status.success?
        raise Failed, "#{status.termsig ? "signal #{status.termsig}" : "exit #{status.exitstatus}"} #{File.read(errors.path, 2000)}".scrub
      end

      JSON.parse(File.read(output.path))
    end
  rescue JSON::ParserError
    raise Failed, "no answer"
  end

  def with_files
    files = Array.new(3) { Tempfile.create(binmode: true) }
    yield(*files)
  ensure
    files&.each { |file| file.close; File.unlink(file.path) }
  end

  def run(input, output, errors)
    pid = Process.spawn(RbConfig.ruby, PROGRAM, in: input, out: output, err: errors, **LIMITS)
    Timeout.timeout(TIME_LIMIT) { Process.wait2(pid).last }.tap { pid = nil }
  rescue Timeout::Error
    raise Failed, "still at it after #{TIME_LIMIT} seconds"
  ensure
    stop(pid) if pid
  end

  # Whoever else is in its group goes too.
  def stop(pid)
    Process.kill(:KILL, -pid)
    Process.wait(pid)
  end
end
