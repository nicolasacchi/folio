require "rails_helper"

RSpec.describe KindleCatalog::Keys do
  describe ".digest" do
    it "is the first 16 hex of SHA-256 over kind, NUL and name (the contract's own values)" do
      expect(described_class.digest("author", "Ilse Varga")).to eq("1f4e02f7b6354335")
      expect(described_class.digest("series", "The Tidewater Quartet")).to eq("60608679b0675fc2")
      expect(described_class.digest("author", "Marguerite Oyelaran")).to eq("0eee8d3054610f4d")
    end

    it "differs by kind, so an author and a series of one name do not collide" do
      expect(described_class.digest("author", "Same")).not_to eq(described_class.digest("series", "Same"))
    end
  end

  describe ".letter_for" do
    it "uses the transliterated first character for authors and series" do
      expect(described_class.letter_for("Émile")).to eq("e")
      expect(described_class.letter_for("Łukasz")).to eq("l")
      expect(described_class.letter_for("  ilse")).to eq("i")
    end

    it "files digits, symbols and unknown scripts under 0" do
      expect(described_class.letter_for("42")).to eq("0")
      expect(described_class.letter_for("¿Qué?")).to eq("0")
      expect(described_class.letter_for("日本")).to eq("0")
      expect(described_class.letter_for("")).to eq("0")
      expect(described_class.letter_for(nil)).to eq("0")
    end

    it "leaves an accented initial alone when asked not to transliterate" do
      expect(described_class.letter_for("Été", transliterate: false)).to eq("0")
    end
  end

  describe ".parse" do
    it "reads name and argument" do
      expect(described_class.parse("front")).to eq([ "front", nil ])
      expect(described_class.parse("author:1f4e02f7b6354335")).to eq([ "author", "1f4e02f7b6354335" ])
      expect(described_class.parse("cat:fiction.sf")).to eq([ "cat", "fiction.sf" ])
    end

    it "refuses what kindled would refuse" do
      [ "", "Front", "a b", "x" * 65, "all:#{'a' * 41}", "all:A", "all:a/b", "all:%41", "a:b:c", "1:a", nil, 5 ].each do |key|
        expect(described_class.parse(key)).to be_nil, key.inspect
      end
    end
  end

  describe "categories" do
    it "writes a stored key with a dot, and reads it back" do
      expect(described_class.category_arg("fiction/sf")).to eq("fiction.sf")
      expect(described_class.category_parts("fiction.sf")).to eq([ "fiction", "sf" ])
      expect(described_class.category_parts("fiction")).to eq([ "fiction", nil ])
      expect(described_class.category_parts("_inbox")).to eq([ "_inbox", nil ])
    end

    it "refuses a malformed argument" do
      [ "", ".sf", "a.b.c", "Fiction", "a-b" ].each do |arg|
        expect(described_class.category_parts(arg)).to be_nil, arg
      end
    end
  end

  it "knows what a public id looks like" do
    expect("e7b5786676cad3a14fd9").to match(described_class::PUBLIC_ID)
    expect("E7B5786676CAD3A14FD9").not_to match(described_class::PUBLIC_ID)
    expect("e7b5786676cad3a14fd").not_to match(described_class::PUBLIC_ID)
  end
end
