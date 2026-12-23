# Thin wrapper around the Calibre CLI tools (ebook-convert, ebook-meta),
# which do all format conversion, metadata and text extraction work.
module Calibre
  # Failures of the Calibre tools. Behaviour that differs between Calibre
  # versions (production runs 6.13.0 from Debian bookworm, development
  # 9.19.0) is never assumed: what a given version does with a KFX input or
  # a protected file is classified from the tool's own stderr, so the same
  # code is right on both.
  #
  # Checked against the 9.19.0 install: there is no KFX input plugin (only
  # calibre/ebooks/metadata/kfx.py, a metadata reader), the Plumber raises
  # "No plugin to handle input format: kfx", and DRMError is raised by the
  # MOBI and EPUB readers. NOT confirmed for 6.13.0 (its sources are not
  # available here), hence the generic detection below.
  class Error < StandardError
    # True when running the same tool on the same file again can only fail
    # the same way (nothing about the environment would change the outcome).
    # Consumers: Conversion.refused_for_good? (via the stored message) and
    # the DRM verdict recorded by the jobs and KindlePrep.
    def permanent? = false
  end

  # Calibre has no input plugin for this format ("No plugin to handle input
  # format: kfx"). A property of the format and the Calibre build, not of the
  # file: never worth retrying.
  class UnsupportedInput < Error
    def permanent? = true
  end

  # Calibre itself refused the file as DRM-protected (DRMError, or the
  # "locked by DRM" message). Folio's own header check can miss a scheme;
  # Calibre's verdict is final for the file: callers record it on the
  # BookFile (mark_drm_from_calibre!), after which Folio hands off.
  class DrmProtected < Error
    def permanent? = true
  end

  UNSUPPORTED_INPUT_PATTERN = /No plugin to handle input format/i
  DRM_PATTERN = /\bDRMError\b|locked by DRM/i

  module_function

  def available?
    @available = system("ebook-convert", "--version", out: File::NULL, err: File::NULL) if @available.nil?
    @available
  end

  def convert(source, target, options: [])
    run("ebook-convert", source.to_s, target.to_s, *options)
    target
  end

  # Parses `ebook-meta` output into { title:, author:, series:, series_index:,
  # language:, description:, published_year: }. Missing keys are absent.
  def metadata(path)
    output = run("ebook-meta", path.to_s)
    fields = parse_meta_output(output)
    meta = {}
    meta[:title] = fields["Title"] if present?(fields["Title"])
    meta[:author] = clean_author(fields["Author(s)"]) if present?(fields["Author(s)"])
    if present?(fields["Series"])
      series, index = parse_series(fields["Series"])
      meta[:series] = series
      meta[:series_index] = index if index
    end
    meta[:language] = fields["Languages"].to_s.split(",").first&.strip if present?(fields["Languages"])
    meta[:description] = strip_html(fields["Comments"]) if present?(fields["Comments"])
    if present?(fields["Published"]) && fields["Published"] =~ /\A(\d{4})/
      meta[:published_year] = Regexp.last_match(1).to_i
    end
    meta
  end

  def extract_cover(path, destination)
    run("ebook-meta", path.to_s, "--get-cover", destination.to_s)
    File.exist?(destination) && File.size(destination).positive?
  rescue Error
    false
  end

  # Converts to plain text for the search index. Returns "" when the format
  # has no extractable text (e.g. image-only comics).
  def extract_text(path)
    Dir.mktmpdir("calibre-text") do |dir|
      target = File.join(dir, "fulltext.txt")
      run("ebook-convert", path.to_s, target)
      File.read(target, encoding: "UTF-8", invalid: :replace, undef: :replace)
    end
  rescue Error
    ""
  end

  def run(*command)
    stdout, stderr, status = Open3.capture3(*command)
    unless status.success?
      raise error_class(stderr, stdout), "#{command.first} failed (#{status.exitstatus}): #{stderr.presence || stdout}".byteslice(0, 4000)
    end
    stdout
  end

  # Picks the Error subclass from the tool's output. Matching is on the
  # message text alone, so it holds on any Calibre version that words it
  # this way, and falls back to the plain (non-permanent) Error otherwise.
  def error_class(stderr, stdout = "")
    output = "#{stderr}\n#{stdout}"
    return UnsupportedInput if output.match?(UNSUPPORTED_INPUT_PATTERN)
    return DrmProtected if output.match?(DRM_PATTERN)

    Error
  end

  def parse_meta_output(output)
    fields = {}
    current = nil
    output.each_line do |line|
      if line =~ /\A([A-Z][^:]{0,30}?)\s*:\s(.*)\z/m
        current = Regexp.last_match(1).strip
        fields[current] = Regexp.last_match(2).strip
      elsif current
        fields[current] << "\n" << line.strip
      end
    end
    fields
  end

  def clean_author(value)
    # "Jane Doe [Doe, Jane]" -> "Jane Doe"; keep multiple authors joined.
    value.gsub(/\s*\[[^\]]*\]/, "").strip.delete_suffix(",")
  end

  def parse_series(value)
    if value =~ /\A(.*)\s+#([\d.]+)\z/
      [ Regexp.last_match(1).strip, Regexp.last_match(2).to_f ]
    else
      [ value.strip, nil ]
    end
  end

  def strip_html(value)
    value.gsub(/<[^>]+>/, " ").squeeze(" ").strip
  end

  def present?(value)
    value.to_s.strip != "" && value.to_s.strip.downcase != "unknown"
  end
end
