# Seeds the data the Playwright e2e suite drives (see reader.spec.js).
# Runs against the isolated e2e database and library root that boot.sh sets
# up via DATABASE_URL / LIBRARY_ROOT, so the RSpec test database is never
# touched. Idempotent: wipes and recreates its own rows on every boot.
require "json"
require_relative "fxl_epub"
require_relative "../spec/support/epub_fixture"
require_relative "novel_epub"

user = User.find_or_initialize_by(email_address: "e2e@example.com")
user.password = "e2e-password"
user.save!

# A highlight outlives its book.
Annotation.where("raw_title LIKE 'E2E %'").delete_all
Book.where("title LIKE 'E2E %'").find_each(&:destroy!)

def materialize(book, filename)
  file = book.book_files.create!(
    format: "epub", path: "e2e/#{filename}",
    size: 0, sha256: "pending-#{filename}", source: "upload"
  )
  yield file.absolute_path
  file.update!(size: File.size(file.absolute_path), sha256: Library.sha256(file.absolute_path))
  file
end

fxl = Book.create!(title: "E2E Fixed-Layout Book", author: "E2E")
materialize(fxl, "fxl.epub") { |path| FxlEpub.write(path) }

reflowable = Book.create!(title: "E2E Reflowable Book", author: "E2E")
materialize(reflowable, "reflowable.epub") { |path| EpubFixture.write(path) }

# Books that were replaced since the reader left them in the middle of chapter
# Beta. Every place below was saved in the old version, and its cfi names
# nothing in the new one.
old_version = "0" * 64
alpha, beta, gamma = %w[Alpha Beta Gamma].map { |name| NovelEpub.chapter(name) }
place = { cfi: "epubcfi(/6/4!/4/98/1:12)", cfi_sha256: old_version, fraction: 0.5, percent: 50.0,
          context: { exact: beta[6].first(150), before: beta[5].last(100), after: beta[6][150, 100] } }

replaced = lambda do |title, chapters|
  book = Book.create!(title: "E2E #{title}", author: "E2E")
  materialize(book, "#{title.parameterize}.epub") { |path| NovelEpub.write(path, chapters) }
  book.reader_positions.create!(user: user, **place)
  book
end

moved = replaced.call("Book With New Paragraphs", [ [ "A new foreword by Serena." ], alpha, [ "Egon added this." ] * 3 + beta, gamma ])
shortened = replaced.call("Book Without The Chapter", [ alpha, gamma ])
unknown = replaced.call("Book From Before Versions", [ alpha, beta, gamma ])
unknown.reader_positions.update_all(cfi_sha256: nil)

passage = beta[6][/\A.*?begins/]
mark = lambda do |device, fingerprint, **more|
  Annotation.create!(book: moved, device: device, user: user, raw_title: moved.title, added_at: Time.current,
                     fingerprint: "e2e-#{fingerprint}", kind: "highlight", content: passage, **more)
end
mark.call(Device.web_reader!, "web", source: "web", color: "yellow", cfi: "epubcfi(/6/4!/4/14,/1:0,/1:13)", cfi_sha256: old_version)
kindle = Device.find_by(name: "e2e-kindle") || Device.create!(name: "e2e-kindle", kind: "kindle")
mark.call(kindle, "kindle", source: "sidecar", position_start: 10, position_end: 20)
mark.call(Device.web_reader!, "gone", source: "web", color: "blue", content: "Words that nobody finds any more in here.",
          cfi: "epubcfi(/6/4!/4/20,/1:0,/1:13)", cfi_sha256: old_version)

# The Playwright suite reads the seeded IDs from here (written on every boot,
# gitignored) rather than hardcoding IDs that change across reseeds.
File.write(
  Rails.root.join("e2e/.seed.json"),
  JSON.pretty_generate({ fxlId: fxl.id, reflowableId: reflowable.id, movedId: moved.id, shortenedId: shortened.id,
                         unknownId: unknown.id })
)

puts "[e2e] seeded user e2e@example.com, fxl book ##{fxl.id}, reflowable book ##{reflowable.id}"
