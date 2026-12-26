# Accepts the Kindle's list of looked-up words, the whole vocab.db (the daemon
# uploads it when it grew), and stores the new ones; a job puts them into the
# readers' notebooks (Library::Vocabulary). The file itself is not kept.
class Api::V1::VocabulariesController < Api::V1::BaseController
  MAX_SIZE = 10.megabytes

  def update
    Dir.mktmpdir("vocabulary") do |dir|
      path = File.join(dir, "vocab.db")
      if IO.copy_stream(request.body, path, MAX_SIZE + 1) > MAX_SIZE
        return render json: { error: "vocabulary too large" }, status: :content_too_large
      end

      stats = Library::Vocabulary.import(current_device, path)
      SettleKindleLookupsJob.request(current_device)
      render json: stats
    end
  rescue Library::VocabularyFile::Invalid
    render json: { error: "not a vocabulary database" }, status: :unprocessable_content
  end
end
