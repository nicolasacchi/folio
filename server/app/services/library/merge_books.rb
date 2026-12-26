# Folds one book into another (duplicate resolution). Non-conflicting
# formats move over — managed files are physically moved under the target's
# directory, external (scanned) ones just re-point — and the source book is
# destroyed once nothing is left on it.
#
# When the target already has the format, an external (scanned) source file
# is dropped: only the library *reference* goes away — the file in the scan
# root is never touched, and the ledger remembers the removal so rescans
# don't resurrect it. Managed files (uploads/conversions) are never deleted
# on conflict; they stay on the source book. Likewise a usable file is never
# dropped in favour of a DRM-protected one of the same format.
class Library::MergeBooks
  def self.call(source, target)
    raise ArgumentError, "cannot merge a book into itself" if source.id == target.id
    # A file-less external entry has nothing to move and must not be deleted
    # by the "source is empty now" cleanup below.
    return [] if source.external_entry?

    [ source, target ].each { |book| settle_places(book) }

    moved = []
    source.book_files.each do |file|
      if (kept = target.file_for(file.format))
        # A protected file already in the slot must never cost the owner the
        # usable copy: the incoming file stays on its own book.
        next if kept.drm_protected? && !file.drm_protected?

        file.destroy! if file.external? && kept.available?
        next
      end

      if file.external?
        file.update!(book_id: target.id)
      else
        destination = Library.file_path(target, file.format)
        FileUtils.mkdir_p(destination.dirname)
        FileUtils.mv(file.absolute_path, destination)
        file.update!(book_id: target.id, path: destination.relative_path_from(Library.root).to_s)
      end
      moved << file.format
    end
    move_import_key(source, target) if moved.include?("epub")

    if !target.cover? && source.cover?
      FileUtils.mkdir_p(Library.covers_root)
      FileUtils.cp(source.cover_path, target.cover_path)
    end

    # A file that lands on an external entry makes it a normal book.
    target.update!(external_entry: false) if moved.any? && target[:external_entry]

    source.reload
    if source.book_files.none?
      # Reading history is the owner's long-term record: it follows the book, and
      # so do the highlights and notes.
      source.reading_samples.update_all(book_id: target.id)
      source.annotations.update_all(book_id: target.id, updated_at: Time.current)
      move_child_books(source, target)
      move_words(source, target)
      # The page of the web it was made from: asked for again, it is this book.
      WebArticle.where(book_id: source.id).update_all(book_id: target.id)
      source.reload.destroy!
    end
    BookSearch.index_book!(target)
    moved
  end

  # The key a program sends the book under (Library::Import) names its EPUB, so
  # it goes where the EPUB went: the next version replaces it there instead of
  # making a new book. The column is unique, hence the source lets go first. The
  # highlights and notes go along, also when the source keeps a file and stays:
  # that program looks for them under the key (Library::Notes), and takes the
  # ones it does not find for deleted.
  def self.move_import_key(source, target)
    return if source.import_key.nil? || target.import_key

    key = source.import_key
    Book.transaction do
      source.update!(import_key: nil)
      target.update!(import_key: key)
      source.annotations.update_all(book_id: target.id, updated_at: Time.current)
    end
  end
  private_class_method :move_import_key

  # A place in a Kindle file counts in the book's current one when nothing else is
  # said. That can be another file after the merge, or be gone, so the places say
  # now which one they mean, and the highlights take their words from it. (Asked
  # of a fresh book: the merge changes the files of these.)
  def self.settle_places(book)
    fresh = Book.find(book.id)
    file = fresh.kindle_file or return

    Reader::KindleText.settle(fresh, file.delivery_sha256)
  end
  private_class_method :settle_places

  # What a parent said about the book for each child follows it too. Hidden
  # wins: whichever of the two was hidden from a child, the merged book is.
  # The target's marks are read afresh, never from its loaded association: a
  # group of duplicates is merged one by one into the same target object.
  def self.move_child_books(source, target)
    marks = ChildBook.where(book_id: target.id).index_by(&:user_id)
    source.child_books.each do |mark|
      if (kept = marks[mark.user_id])
        kept.update!(allowed: false) if kept.allowed? && !mark.allowed?
      else
        mark.update!(book: target)
      end
    end
  end
  private_class_method :move_child_books

  # The words readers looked up in it. A reader who has the same word from both
  # books keeps it once.
  def self.move_words(source, target)
    words = VocabEntry.where(book_id: target.id).index_by { |entry| [ entry.user_id, entry.lemma, entry.lang ] }
    source.vocab_entries.each do |entry|
      if (kept = words[[ entry.user_id, entry.lemma, entry.lang ]])
        kept.absorb!(entry)
      else
        entry.update_columns(book_id: target.id)
      end
    end
    KindleLookup.where(book_id: source.id).update_all(book_id: target.id)
  end
  private_class_method :move_words
end
