module CatalogHelper
  # Human labels for CatalogOperationJob's operation keys, for the Catalog
  # page's "Catalog operations" status line.
  CATALOG_OPERATION_LABELS = {
    "convert_all" => "Convert to Kindle format",
    "index_fulltext" => "Full-text indexing",
    "merge_duplicates" => "Merge duplicates",
    "enrich_all" => "Metadata enrichment",
    "embed_all" => "Semantic reindex",
    "embed_chunks_all" => "Chunk-level semantic reindex"
  }.freeze

  # What the everyday background jobs do, for the Catalog page's "Failed
  # jobs". Any other job is shown by its class name in words.
  JOB_LABELS = {
    "ActionMailer::MailDeliveryJob" => "E-mail",
    "ConvertBookJob" => "Conversion",
    "EmbedBookChunksJob" => "Meaning search inside a book",
    "EmbedBookJob" => "Meaning search and similar books",
    "EnrichBookJob" => "Metadata enrichment",
    "EnsureKindleFormatJob" => "Check for a Kindle format",
    "IndexBookJob" => "Search index",
    "IngestUploadJob" => "Upload",
    "KindleWritebackJob" => "Web reader's position for the Kindle",
    "LocateWebPositionJob" => "Web reader's page in the Kindle's copy",
    "OcrBookJob" => "OCR of a scanned PDF",
    "ParseSidecarJob" => "Reading state from a Kindle",
    "PrepareKindleFileJob" => "Copy for a Kindle",
    "RefreshReaderPicksJob" => "Picks for a reader on the Kindle",
    "ScanLibraryJob" => "Library scan",
    "SettleKindleLookupsJob" => "Words looked up on a Kindle",
    "SolidQueue::RecurringJob" => "Clean-up of the job queue",
    "TextCompanionJob" => "Text version of a PDF",
    "WebArticleJob" => "Book from a web page"
  }.freeze

  def job_label(job_class)
    JOB_LABELS.fetch(job_class) { job_class.demodulize.delete_suffix("Job").underscore.humanize }
  end

  def catalog_operation_label(operation)
    CATALOG_OPERATION_LABELS.fetch(operation.to_s, operation.to_s.tr("_", " "))
  end

  def catalog_state_stamp_class(state)
    case state.to_s
    when "done" then "stamp stamp--ready"
    when "failed" then "stamp stamp--failed"
    else "stamp stamp--pending"
    end
  end
end
