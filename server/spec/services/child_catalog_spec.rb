require "rails_helper"

RSpec.describe ChildCatalog do
  let(:egon) { create(:user, email_address: "egon@example.com", name: "Egon", child: true) }
  let(:elmer) { create(:user, email_address: "elmer@example.com", name: "Elmer", child: true) }

  def say(child, book, allowed) = ChildBook.create!(user: child, book: book, allowed: allowed)

  def kids_book(**attributes) = create(:book, category: "fiction/kids_ya", **attributes)

  it "holds the books of the child's categories, the ones a parent added, and the child's own" do
    shelf = kids_book
    added = create(:book)
    own = create(:book, category: "fiction/crime")
    removed = create(:book)
    create(:delivery, book: own, device: create(:device), owner: egon)
    create(:delivery, book: removed, device: create(:device), owner: egon, delivered_at: 9.days.ago, removed_at: 1.day.ago)
    say(egon, added, true)
    # Everything else: another category, a shared book, and what is a brother's.
    create(:book, category: "fiction/fantasy")
    create(:delivery, book: create(:book), device: create(:device))
    create(:delivery, book: create(:book), device: create(:device), owner: elmer)
    say(elmer, create(:book), true)

    expect(described_class.books(egon)).to contain_exactly(shelf, added, own, removed)
  end

  it "hiding a book wins over its category, over adding it and over owning it" do
    hidden = kids_book
    create(:delivery, book: hidden, device: create(:device), owner: egon)
    say(egon, hidden, true).update!(allowed: false)

    expect(described_class.books(egon)).to eq([])
    expect(described_class.books(elmer)).to eq([ hidden ])
  end

  it "an empty list of categories means only the books a parent added" do
    kids_book
    create(:book)
    added = create(:book)
    say(egon, added, true)

    egon.update!(child_categories: [ "" ])

    expect(described_class.books(egon.reload)).to eq([ added ])
  end

  it "names, for each book, the children it suits" do
    both = kids_book
    his = create(:book)
    nobodys = create(:book, category: "fiction/crime")
    say(egon, his, true)
    elmer
    create(:user, email_address: "nik@example.com")

    expect(described_class.children_by_book([ both, his, nobodys ].map(&:id)))
      .to eq(both.id => [ egon.id.to_s, elmer.id.to_s ], his.id => [ egon.id.to_s ])
  end

  it "says why a book is in the catalog exactly when it is" do
    device = create(:device)
    books = {
      category: kids_book, added: create(:book), hidden: kids_book, own: create(:book), nil => create(:book)
    }
    say(egon, books[:added], true)
    say(egon, books[:hidden], false)
    create(:delivery, book: books[:own], device: device, owner: egon)

    books.each do |expected, book|
      standing = described_class.standing(egon, book, egon.child_books.find_by(book: book))

      expect(standing).to eq(expected)
      expect(described_class.books(egon).exists?(book.id)).to be(!expected.in?([ nil, :hidden ])), expected.inspect
    end
  end
end
