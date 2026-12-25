FactoryBot.define do
  factory :import_token do
    user
    sequence(:name) { |n| "program-#{n}" }
  end
end
