class LibraryScansController < ApplicationController
  # Protected files are neither deliverable nor a conversion source, so a
  # protected-only book is not "to convert" (the button would never clear).
  def self.to_convert_count
    deliverable = BookFile.available.unprotected.where(format: Book::KINDLE_FORMATS).select(:book_id)
    convertible = BookFile.available.unprotected.where(format: Conversion::SOURCE_PREFERENCE).select(:book_id)
    Book.where.not(id: deliverable).where(id: convertible).count
  end

  # Refusals of, and old failures on, DRM-protected files are an outcome,
  # not a conversion problem.
  def self.failed_conversions_count
    Conversion.where(status: "failed")
      .where("conversions.error IS NULL OR conversions.error != ?", Conversion::DRM_REFUSAL)
      .where.not(book_file_id: BookFile.drm_protected.select(:id)).count
  end

  def show
    @roots = Library::Scan.roots
    @progress = Library::Scan.progress
    @counts = ImportFile.group(:status).count
    @total = @counts.values.sum
    @problems = ImportFile.problems.order(updated_at: :desc).limit(50)

    @catalog = Rails.cache.fetch("catalog_counts", expires_in: 1.minute) do
      {
        books: Book.count,
        to_convert: self.class.to_convert_count,
        # Opted-in but not yet indexed — Book.where(has_fulltext: false)
        # alone would count every other book forever now that fulltext is opt-in.
        fulltext_pending: Book.where(fulltext_enabled: true, has_fulltext: false).count,
        duplicate_groups: Library::DuplicateGroups.count,
        to_enrich: Book.where(external_entry: false).where(description: [ nil, "" ]).where(enriched_at: nil).count,
        embedded: Library::Embeddings.available? ? Library::Embeddings.count : nil,
        chunk_book_count: Library::Embeddings.available? ? Library::Embeddings.chunk_book_count : nil,
        queued: SolidQueue::Job.where(class_name: CatalogController::BATCH_JOB_CLASSES, finished_at: nil).count,
        # Refusals of DRM-protected files are an outcome, not a failure.
        failed_conversions: self.class.failed_conversions_count,
        drm_protected: BookFile.drm_protected.count,
        drm_unchecked: BookFile.drm_unchecked.count
      }
    end
    @catalog_progress = CatalogOperationJob.progress
    @failed_jobs = Current.user.admin? ? FailedJobs.groups : []
  end

  def create
    ScanLibraryJob.perform_later
    redirect_to library_scan_path, notice: "Library scan queued."
  end

  def prune
    pruned = Library::Scan.prune_missing!
    redirect_to library_scan_path, notice: "Removed #{helpers.pluralize(pruned, 'missing file')} from the library."
  end
end
