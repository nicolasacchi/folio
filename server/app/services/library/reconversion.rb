# Makes the copies again that Folio converted from a file whose content has
# changed. The old copy stays until the new one is there and takes its place
# (ConvertBookJob).
#
# A conversion remembers which content it read (Conversion#source_sha256), so a
# copy that is already of the present content is left alone, and calling this
# twice does the work once.
class Library::Reconversion
  def self.call(book_file)
    return if book_file.drm_protected?

    made_from = book_file.conversions.where(kind: "calibre", status: "completed").order(:finished_at, :id)
                         .pluck(:target_format, :source_sha256).to_h
    outdated = made_from.reject { |_format, sha256| sha256 == book_file.sha256 }.keys
    book_file.book.book_files.where(source: "converted", format: outdated).pluck(:format).each do |format|
      convert(book_file, format)
    end
  end

  # Once more, when the source changed while a conversion was reading it: what
  # that one made, or failed to make, is of the old content.
  def self.catch_up(conversion)
    source = BookFile.find_by(id: conversion.book_file_id)
    convert(source, conversion.target_format) if source && source.sha256 != conversion.source_sha256
  end

  # The database allows one active conversion per book and format. Where there
  # is one, it reads the new content or catches up at its end.
  def self.convert(book_file, format)
    conversion = book_file.book.conversions.create!(book_file: book_file, target_format: format)
    ConvertBookJob.perform_later(conversion.id)
  rescue ActiveRecord::RecordNotUnique
    nil
  end
  private_class_method :convert
end
