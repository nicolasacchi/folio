require "rails_helper"

RSpec.describe KindleCatalog::Text do
  describe ".clean" do
    it "turns control characters into spaces, squishes, and truncates by characters" do
      expect(described_class.clean("  a\tb\n\u0007c \u0000 d  ", 50)).to eq("a b c d")
      expect(described_class.clean("é" * 10, 5)).to eq("éééé…")
      expect(described_class.clean("abc", 3)).to eq("abc")
    end

    it "survives invalid bytes and nil" do
      expect(described_class.clean("bad \xff byte", 50)).to eq("bad byte")
      expect(described_class.clean(nil, 50)).to eq("")
    end
  end

  describe ".plain" do
    it "drops tags and scripts, decodes entities, and keeps what is left as text" do
      text = described_class.plain("<p onclick='x()'>Hello &amp; <b>welcome</b></p><script>steal()</script>", 100)

      expect(text).to eq("Hello & welcome")
    end

    it "drops several script and style blocks, whatever the case of the tags" do
      html = "a<STYLE>x{}</style>b<script type='x'>y()</script >c<script>never closed"

      expect(described_class.plain(html, 100)).to eq("abcnever closed")
    end

    it "stays quick on thousands of unclosed script openers" do
      started = Process.clock_gettime(Process::CLOCK_MONOTONIC)

      described_class.plain("<script " * 20_000, 600)

      expect(Process.clock_gettime(Process::CLOCK_MONOTONIC) - started).to be < 0.5
    end

    it "returns an empty string for nothing" do
      expect(described_class.plain(nil, 10)).to eq("")
    end
  end

  describe ".query" do
    it "trims, removes control characters, and cuts at 80 bytes on a character boundary" do
      expect(described_class.query("  two\twords\n")).to eq("two words")
      expect(described_class.query("é" * 100).bytesize).to eq(80)
      expect(described_class.query("é" * 100)).to be_valid_encoding
      expect(described_class.query(("a" * 79) + "é")).to eq("a" * 79)
    end

    it "is empty for anything that is not a string" do
      expect(described_class.query(nil)).to eq("")
      expect(described_class.query([ "x" ])).to eq("")
    end
  end

  describe ".count_words" do
    it "pluralizes and groups thousands" do
      expect(described_class.count_words(1, "book")).to eq("1 book")
      expect(described_class.count_words(0, "book")).to eq("0 books")
      expect(described_class.count_words(3412, "book")).to eq("3,412 books")
      expect(described_class.count_words(2, "series")).to eq("2 series")
    end
  end

  describe ".snippet_pairs" do
    let(:open_mark) { described_class::HIT_OPEN }
    let(:close_mark) { described_class::HIT_CLOSE }

    it "splits at the hit markers into [text, is_hit] pairs, keeping the spaces beside a hit" do
      raw = "…the oldest #{open_mark}lamplighter#{close_mark} on the quay…"

      expect(described_class.snippet_pairs(raw)).to eq(
        [ [ "…the oldest ", false ], [ "lamplighter", true ], [ " on the quay…", false ] ]
      )
    end

    it "treats literal markup as plain text" do
      raw = "a <mark>fake</mark> #{open_mark}real#{close_mark}"

      expect(described_class.snippet_pairs(raw)).to eq([ [ "a <mark>fake</mark> ", false ], [ "real", true ] ])
    end

    it "keeps 240 characters in all at most, and is nil when there is nothing" do
      pairs = described_class.snippet_pairs("x" * 200 + "#{open_mark}#{'y' * 200}#{close_mark}")

      expect(pairs.sum { |text, _| text.length }).to eq(240)
      expect(described_class.snippet_pairs("")).to be_nil
      expect(described_class.snippet_pairs(nil)).to be_nil
    end

    it "removes control characters inside a piece" do
      expect(described_class.snippet_pairs("a\u0007\nb")).to eq([ [ "a b", false ] ])
    end
  end
end
