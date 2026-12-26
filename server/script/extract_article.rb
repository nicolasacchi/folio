# Finds the article of a web page: Library::ArticleProcess starts this, one
# process for each page. In comes one line of JSON (url, charset) and then the
# bytes of the page; out goes the answer of Library::ArticleExtraction as JSON,
# `null` when the page has no article. Any other end than 0 means that the page
# asked for too much.
ENV["BUNDLE_GEMFILE"] ||= File.expand_path("../Gemfile", __dir__)
require "bundler/setup"
require "json"
require "date"
require "etc"
require "cgi"
require "active_support"
require "active_support/core_ext/object/blank"
require "active_support/core_ext/object/inclusion"
require "active_support/core_ext/enumerable"
require "active_support/core_ext/string/filters"
require "nokogiri"
require "readability"

module Library; end
%w[web_address article_markup article_extraction].each { |name| require_relative "../app/services/library/#{name}" }

# What a page may use on top of the program itself. Long articles of
# Wikipedia take a quarter of it.
MEMORY = 512 * 1024**2
if File.exist?("/proc/self/statm") # Linux; a Mac has no such limit
  pages = File.read("/proc/self/statm").to_i
  Process.setrlimit(Process::RLIMIT_AS, pages * Etc.sysconf(Etc::SC_PAGESIZE) + MEMORY)
end

$stdin.binmode
about = JSON.parse($stdin.gets)
found = Library::ArticleExtraction.new(url: about["url"], charset: about["charset"], body: $stdin.read).call
$stdout.write(JSON.generate(found))
