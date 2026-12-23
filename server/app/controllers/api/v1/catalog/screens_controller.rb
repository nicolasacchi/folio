# GET /api/v1/catalog/screen?k=&p=&q=&u= — any screen of the catalog, for the
# reader `u` names when it names one.
class Api::V1::Catalog::ScreensController < Api::V1::Catalog::BaseController
  rescue_from KindleCatalog::NotFound do
    render_error "not_found", :not_found
  end

  rescue_from KindleCatalog::NotesOff do
    render_error "notes_off", :not_found
  end

  def show
    screen = KindleCatalog::Screen.call(device: current_device, key: string_param(:k), page: string_param(:p),
                                        query: string_param(:q), reader: current_reader)
    render json: screen
  end

  private

  # A parameter that is not a plain string (an array, a hash) counts as absent.
  def string_param(name)
    value = params[name]
    value.is_a?(String) ? value : nil
  end
end
