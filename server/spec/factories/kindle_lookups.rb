FactoryBot.define do
  factory :kindle_lookup do
    device
    sequence(:lookup_key) { |n| "lookup-#{n}" }
    word { "mice" }
    lang { "en" }
    looked_up_at { Time.current }
  end
end
