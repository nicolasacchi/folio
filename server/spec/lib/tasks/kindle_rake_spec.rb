require "rails_helper"

RSpec.describe "kindle:reprepare_missing_covers" do
  # Not Rails.application.load_tasks: that would double every task already loaded.
  before(:all) do
    require "rake"
    Rake::Task.define_task(:environment) unless Rake::Task.task_defined?(:environment)
    load Rails.root.join("lib/tasks/kindle.rake") unless Rake::Task.task_defined?("kindle:reprepare_missing_covers")
  end

  let(:task) { Rake::Task["kindle:reprepare_missing_covers"] }
  let(:jpeg) { "\xFF\xD8\xFF\xE0jpeg".b }
  let(:book) { create(:book) }
  let(:file) { create(:book_file, book: book, format: "mobi", sha256: "src") }

  def prepared_copy(book_file, cover_offset:)
    dest = Library::KindlePrep.root.join("#{book_file.book.public_id}.mobi")
    MobiFixture.write_with_images(dest.to_s, images: [ jpeg ], cover_offset: cover_offset)
    book_file.update!(prepared_path: dest.relative_path_from(Library.base_root).to_s,
                      prepared_source_sha256: "src")
  end

  def give_cover(a_book)
    FileUtils.mkdir_p(Library.cover_path(a_book).dirname)
    File.binwrite(Library.cover_path(a_book), jpeg)
  end

  after do
    task.reenable
    ENV.delete("APPLY")
  end

  it "is a dry run by default" do
    give_cover(book)
    prepared_copy(file, cover_offset: 80)

    expect { task.invoke }.to output(/would requeue #{book.public_id}/).to_stdout
    expect(PrepareKindleFileJob).not_to have_been_enqueued
    expect(file.reload.prepared_source_sha256).to eq("src")
  end

  it "marks the copy stale and re-enqueues the job with APPLY=1" do
    ENV["APPLY"] = "1"
    give_cover(book)
    prepared_copy(file, cover_offset: 80)

    expect { task.invoke }.to output(/requeue #{book.public_id}/).to_stdout
    expect(PrepareKindleFileJob).to have_been_enqueued.with(book.id)
    expect(file.reload).to be_needs_preparation
  end

  it "ignores copies with a resolvable cover, books without a cover, and DRM files" do
    ENV["APPLY"] = "1"
    give_cover(book)
    prepared_copy(file, cover_offset: 0)

    no_cover = create(:book_file, book: create(:book), format: "mobi", sha256: "src")
    prepared_copy(no_cover, cover_offset: 80)

    drm_book = create(:book)
    give_cover(drm_book)
    drm = create(:book_file, book: drm_book, format: "mobi", sha256: "src", drm: "calibre")
    prepared_copy(drm, cover_offset: 80)

    expect { task.invoke }.to output(/0 prepared copies/).to_stdout
    expect(PrepareKindleFileJob).not_to have_been_enqueued
  end
end
