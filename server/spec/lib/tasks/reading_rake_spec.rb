require "rails_helper"

RSpec.describe "reading:measure_positions" do
  # Not Rails.application.load_tasks: that would double every task already loaded.
  before(:all) do
    require "rake"
    Rake::Task.define_task(:environment) unless Rake::Task.task_defined?(:environment)
    load Rails.root.join("lib/tasks/reading.rake") unless Rake::Task.task_defined?("reading:measure_positions")
  end

  let(:task) { Rake::Task["reading:measure_positions"] }
  let(:book) { create(:book, title: "A Private Title") }

  after { task.reenable }

  it "says in which half the highlights' positions fit their text, without naming a book or a passage" do
    mobi6 = "<html><head>#{"<guide></guide>" * 100}</head>#{novel}</html>"
    kindle_text_file(book, kf8: novel, mobi6: mobi6)
    [ 40, 120 ].each do |number|
      create(:annotation, book: book, content: page_at(number)["exact"], position_start: offset_of(novel, number))
    end
    create(:reader_position, book: book, fraction: 0.6, percent: 60.0, context: page_at(120))

    expect { task.invoke }.to output(
      a_string_matching(/KF8: 2 found.*\n  2 within 5,.*from 0 to 0 bytes\nMOBI6: 2 found.*\n  0 within 5, 0 within 50,/)
        .and(a_string_including("1 word for word, 0 piece by piece"))
        .and(satisfy { |text| text.exclude?("Private") && text.exclude?("harbour") })
    ).to_stdout
  end
end
