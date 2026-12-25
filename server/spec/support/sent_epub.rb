# EPUBs as another program sends them. What Calibre would read out of one (its
# title, author, cover...) lies in the file itself as JSON, so that the stubbed
# Calibre answers for the very file it is asked about, and two versions of a
# book are two different files.
module SentEpub
  module_function

  def build(**about)
    DrmFixture.zip(EpubFixture::ENTRIES + [ [ "OEBPS/about.json", "<<#{about.to_json}>>" ] ])
  end

  def about(path)
    json = File.binread(path)[/<<(\{.*\})>>/m, 1]
    json ? JSON.parse(json).symbolize_keys : {}
  end

  # Lets Calibre answer from the files of #build in this example.
  def stub_calibre(example)
    example.instance_exec do
      allow(Calibre).to receive(:metadata) { |path| SentEpub.about(path) }
      allow(Calibre).to receive(:extract_cover) do |path, destination|
        cover = SentEpub.about(path)[:cover]
        File.write(destination, cover) if cover
        cover.present?
      end
      allow(Library::Embeddings).to receive(:available?).and_return(false)
    end
  end
end
