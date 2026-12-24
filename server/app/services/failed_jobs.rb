# The background jobs that failed. Solid Queue keeps each one, with its
# error, until somebody decides about it: here they are grouped by kind of
# job for the admin's Catalog page, and a whole group is run again or
# forgotten at once.
module FailedJobs
  # A retried job runs after everything its queue holds at the ordinary
  # priority (0; a lower number goes first). Without this it would run before,
  # because at the same priority the oldest job goes first: a book added just
  # now would wait for all the retried ones.
  RETRY_PRIORITY = 10

  # Jobs handled per transaction, so that the workers never wait long for the
  # queue database's write lock however many jobs failed.
  BATCH = 500

  # The newest failures of a group that are looked at for its books.
  DETAILS = 10

  # What the first argument of a job is the id of.
  BOOK_JOBS = %w[IndexBookJob EmbedBookJob EmbedBookChunksJob EnrichBookJob EnsureKindleFormatJob
                 PrepareKindleFileJob KindleWritebackJob LocateWebPositionJob].freeze
  CONVERSION_JOBS = %w[ConvertBookJob OcrBookJob TextCompanionJob].freeze

  # books and operations (of CatalogOperationJob) are those of the group's
  # DETAILS newest failures.
  Group = Data.define(:job_class, :count, :newest_id, :last_failed_at, :error, :books, :operations) do
    def more?
      count > DETAILS
    end
  end

  module_function

  # What the groups hold together. A failure can outlive its job's row; it is
  # in no group, and nobody could run it again or dismiss it.
  def count
    SolidQueue::FailedExecution.joins(:job).count
  end

  # The kind that failed last comes first.
  def groups
    SolidQueue::FailedExecution.joins(:job).group("solid_queue_jobs.class_name").count
      .filter_map { |job_class, count| group(job_class, count) }
      .sort_by { |group| -group.newest_id }
  end

  # Runs the failed jobs of one kind again, up to the failure +up_to+ (the
  # newest one the admin saw). Returns how many. A job whose book is gone
  # finds nothing to do and ends.
  def try_again(job_class, up_to:)
    each_batch(job_class, up_to) do |jobs|
      conversions(job_class, arguments(jobs)).each(&:requeue!)
      SolidQueue::Job.where(id: jobs.map(&:id)).update_all(priority: RETRY_PRIORITY)
      SolidQueue::FailedExecution.retry_all(jobs)
    end
  end

  # Forgets the failed jobs of one kind, up to the failure +up_to+. Returns
  # how many. A conversion that was still waiting for its job is marked
  # failed: an active one would keep the book from being converted again.
  def dismiss(job_class, up_to:)
    each_batch(job_class, up_to) do |jobs|
      conversions(job_class, arguments(jobs)).active.each { |conversion| conversion.mark_failed!(Conversion::TIMEOUT_ERROR) }
      SolidQueue::FailedExecution.discard_all_from_jobs(jobs)
    end
  end

  # nil when the group was dealt with since it was counted.
  def group(job_class, count)
    failures = SolidQueue::FailedExecution.eager_load(:job).where(solid_queue_jobs: { class_name: job_class })
      .order(id: :desc).limit(DETAILS).to_a
    newest = failures.first
    return unless newest

    details = arguments(failures.map(&:job))
    Group.new(
      job_class: job_class,
      count: count,
      newest_id: newest.id,
      last_failed_at: newest.created_at,
      error: newest.message.to_s[/\S.*/],
      books: Book.where(id: book_ids(job_class, details)).order(:title).to_a,
      operations: job_class == "CatalogOperationJob" ? details.map(&:first).uniq : []
    )
  end

  # Each job's own arguments, as Active Job serialized them.
  def arguments(jobs)
    jobs.map { |job| job.arguments["arguments"] }
  end

  def book_ids(job_class, arguments)
    case job_class
    when *BOOK_JOBS then arguments.map(&:first)
    when *CONVERSION_JOBS then conversions(job_class, arguments).pluck(:book_id)
    when "ParseSidecarJob" then ReadingState.where(id: arguments.map(&:first)).pluck(:book_id)
    when "IngestUploadJob" then arguments.map { |_path, options| options["book_id"] }
    else []
    end
  end

  def conversions(job_class, arguments)
    return Conversion.none unless CONVERSION_JOBS.include?(job_class)

    Conversion.where(id: arguments.map(&:first))
  end

  def each_batch(job_class, up_to)
    handled = 0
    SolidQueue::Job.joins(:failed_execution)
      .where(class_name: job_class, solid_queue_failed_executions: { id: ..up_to })
      .find_in_batches(batch_size: BATCH) do |jobs|
        yield jobs
        handled += jobs.size
      end
    handled
  end
end
