# Extracts best-effort progress signals from a freshly synced .sdr bundle
# (see Library::SidecarProgress). Cheap (tar.gz inspection, no Calibre),
# so it lives on the default queue. The annotations of a bundle that a Kindle
# sent are rows already when this runs; they are read once more because a
# clipping or the text of the book can have come since.
class ParseSidecarJob < ApplicationJob
  queue_as :default

  def perform(reading_state_id)
    state = ReadingState.find_by(id: reading_state_id)
    return unless state && File.exist?(state.absolute_path)

    result = Library::SidecarProgress.parse(state.absolute_path)
    state.assign_attributes(
      sidecar_files: result.files,
      last_position: result.last_position,
      annotation_count: result.annotation_count,
      progress_source: result.source,
      parsed_at: Time.current
    )
    state.progress_percent = estimate_percent(state)
    state.save!
    ReadingSample.record_from_state(state)
    Library::SidecarAnnotations.import_bundle(state)
    Reader::KindleText.save_words(state.book, state.kindle_sha256) if state.kindle_sha256
  end

  private

  # Sidecar positions are offsets into the uncompressed text of the file on
  # that Kindle, and of the half of it the reader opened, so that text's
  # length is the denominator: of the version the sidecar was sent with, or of
  # the file the Kindle is given now when it does not say or nobody knows that
  # one. The file size fallback (markup/images included) stays rough — hence
  # the "~" in the UI.
  def estimate_percent(state)
    position = state.last_position
    return nil unless position&.positive?

    denominator = text_length(state)
    return nil unless denominator&.positive?

    ((position.to_f / denominator) * 100).clamp(0.0, 100.0).round(1)
  end

  def text_length(state)
    if state.kindle_sha256 && (text = Reader::KindleText.find(state.book, state.kindle_sha256, half: state.text_half))
      return text.length
    end

    file = state.book.kindle_file
    return nil unless file

    variant = Delivery.find_by(book_id: state.book_id, device_id: state.device_id)&.variant || "auto"
    Library::Mobi.text_length(file.delivery_path(variant: variant), half: state.text_half) ||
      file.delivery_size(variant: variant).to_i
  end
end
