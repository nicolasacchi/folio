require "rails_helper"

RSpec.describe FailedJobs do
  include FailedJobRows

  def newest_failure = SolidQueue::FailedExecution.maximum(:id)

  def waiting_job_ids = SolidQueue::ReadyExecution.ordered.pluck(:job_id)

  describe ".groups" do
    it "is empty while nothing failed" do
      SolidQueue::Job.enqueue(IndexBookJob.new(create(:book).id))

      expect(described_class.groups).to eq([])
      expect(described_class.count).to eq(0)
    end

    it "neither lists nor counts a failure whose job is gone" do
      book = create(:book)
      orphan = fail_job(IndexBookJob.new(book.id))
      fail_job(IndexBookJob.new(book.id))
      # The key is checked at commit, which an example never reaches.
      SolidQueue::Record.connection.execute("PRAGMA defer_foreign_keys = ON")
      SolidQueue::FailedExecution.where(job_id: orphan.id).update_all(job_id: 0)

      expect(described_class.groups.sole.count).to eq(1)
      expect(described_class.count).to eq(1)
    end

    it "groups the failures by kind of job, the last kind to fail first, with the newest error's first line" do
      dune = create(:book, title: "Dune")
      emma = create(:book, title: "Emma")
      last_failure = 2.days.ago.change(usec: 0)
      fail_job(IndexBookJob.new(emma.id), at: 3.days.ago)
      fail_job(IndexBookJob.new(dune.id), at: last_failure,
                                          error: RuntimeError.new("\ndatabase is locked\nin line 12"))
      fail_job(EnrichBookJob.new(dune.id), at: 1.day.ago)

      enrichment, indexing = described_class.groups

      expect(enrichment).to have_attributes(job_class: "EnrichBookJob", count: 1, books: [ dune ])
      expect(indexing).to have_attributes(job_class: "IndexBookJob", count: 2, error: "database is locked",
                                          books: [ dune, emma ])
      expect(indexing.last_failed_at).to eq(last_failure)
    end

    it "finds the book behind a conversion, a Kindle's reading state and an upload meant for a book" do
      converted, read, uploaded = create_list(:book, 3)
      source = create(:book_file, book: converted, format: "epub")
      fail_job(ConvertBookJob.new(create(:conversion, book: converted, book_file: source, target_format: "mobi").id))
      fail_job(ParseSidecarJob.new(create(:reading_state, book: read).id))
      fail_job(IngestUploadJob.new("/tmp/stash/a.epub", original_filename: "a.epub", book_id: uploaded.id))
      fail_job(IngestUploadJob.new("/tmp/stash/b.epub", original_filename: "b.epub"))

      books = described_class.groups.to_h { |group| [ group.job_class, group.books ] }

      expect(books).to eq("ConvertBookJob" => [ converted ], "ParseSidecarJob" => [ read ],
                          "IngestUploadJob" => [ uploaded ])
    end
  end

  describe ".try_again" do
    it "queues every failed job of the kind, over as many batches as it takes, and none of another kind" do
      stub_const("FailedJobs::BATCH", 2)
      failed = Array.new(5) { fail_job(IndexBookJob.new(create(:book).id)) }
      other = fail_job(EnrichBookJob.new(create(:book).id))

      expect(described_class.try_again("IndexBookJob", up_to: newest_failure)).to eq(5)

      expect(waiting_job_ids).to match_array(failed.map(&:id))
      expect(SolidQueue::FailedExecution.pluck(:job_id)).to eq([ other.id ])
    end

    it "lets a book that was added since be indexed before the retried ones" do
      old = fail_job(IndexBookJob.new(create(:book).id))
      added = SolidQueue::Job.enqueue(IndexBookJob.new(create(:book).id))

      described_class.try_again("IndexBookJob", up_to: newest_failure)

      expect(waiting_job_ids).to eq([ added.id, old.id ])
    end

    it "runs a job whose book was deleted without failing again" do
      book = create(:book)
      job = fail_job(IndexBookJob.new(book.id))
      book.destroy!

      expect(described_class.groups.sole.books).to eq([])
      described_class.try_again("IndexBookJob", up_to: newest_failure)

      expect { ActiveJob::Base.execute(job.reload.arguments) }.not_to raise_error
    end

    it "puts the conversion of a failed job back to pending, or the job would pass over it" do
      conversion = create(:conversion, status: "failed", error: "disk full", finished_at: 1.hour.ago)
      fail_job(ConvertBookJob.new(conversion.id))

      described_class.try_again("ConvertBookJob", up_to: newest_failure)

      expect(conversion.reload).to have_attributes(status: "pending", error: nil, finished_at: nil)
    end

    it "leaves a conversion as it is when another one of the same book and format is under way" do
      failed = create(:conversion, status: "failed", error: "disk full")
      create(:conversion, book: failed.book, book_file: failed.book_file, status: "running", started_at: Time.current)
      fail_job(ConvertBookJob.new(failed.id))

      expect(described_class.try_again("ConvertBookJob", up_to: newest_failure)).to eq(1)

      expect(failed.reload).to be_failed
    end

    it "does not run a finished conversion again" do
      conversion = create(:conversion, status: "completed", finished_at: 1.hour.ago)
      fail_job(ConvertBookJob.new(conversion.id))

      described_class.try_again("ConvertBookJob", up_to: newest_failure)

      expect(conversion.reload).to be_completed
    end
  end

  describe ".dismiss" do
    it "forgets the failures that were shown, and keeps one that came later" do
      shown = fail_job(IndexBookJob.new(create(:book).id))
      up_to = newest_failure
      later = fail_job(IndexBookJob.new(create(:book).id))

      expect(described_class.dismiss("IndexBookJob", up_to: up_to)).to eq(1)

      expect(SolidQueue::Job.exists?(shown.id)).to be(false)
      expect(SolidQueue::FailedExecution.pluck(:job_id)).to eq([ later.id ])
      expect(waiting_job_ids).to eq([])
    end

    it "does not leave a conversion waiting for a job that is gone" do
      conversion = create(:conversion, status: "pending")
      fail_job(ConvertBookJob.new(conversion.id))

      described_class.dismiss("ConvertBookJob", up_to: newest_failure)

      expect(conversion.reload).to be_failed
      expect(Conversion.failed_before?(conversion.book_file, conversion.target_format)).to be(false)
    end
  end
end
