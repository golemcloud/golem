use crate::location_details::LocationDetails;
use golem_rust::agentic::{
    AgentStream, BasicModality, Multimodal, UnstructuredBinary, UnstructuredText,
};
use golem_rust::{agent_definition, agent_implementation, prompt};

// These agent methods are tools, since they take arguments, but with constructor params
#[agent_definition(serial = true)]
trait WeatherAgent {
    #[prompt("You are a weather agent. Help the user get weather information for cities.")]
    fn new(name: String) -> Self;

    #[prompt("Get a weather report for a specific city")]
    fn get_weather_report_for_city(&self, city: String) -> String;
    fn get_weather_report_for_city_with_images(&self, city: String) -> Multimodal;
    fn get_weather_report_for_city_text(&self, city: String) -> UnstructuredText;
    fn get_snow_fall_image_for_city(&self, city: String) -> UnstructuredBinary<String>;
    fn get_lat_long_for_city(&self, city: String) -> LocationDetails;
    #[prompt("Stream a weather report for a specific city")]
    fn stream_weather_report_for_city(&self, city: String) -> AgentStream<String>;
}

struct MyDynamicWeatherToolImpl {
    name: String,
}

#[agent_implementation]
impl WeatherAgent for MyDynamicWeatherToolImpl {
    fn new(name: String) -> Self {
        Self { name }
    }

    fn get_weather_report_for_city(&self, city: String) -> String {
        format!("Agent {}: This is a weather report for {}", self.name, city)
    }

    fn get_weather_report_for_city_with_images(&self, city: String) -> Multimodal {
        Multimodal::new([
            BasicModality::text(format!(
                "Agent: {}, This is an image of the snow fall in {}.",
                self.name, city
            )),
            BasicModality::binary(vec![1, 2, 3], "image/png"),
        ])
    }

    fn get_weather_report_for_city_text(&self, city: String) -> UnstructuredText {
        UnstructuredText::from_inline_any(format!(
            "Agent: {}, This is an unstructured weather report for {}.",
            self.name, city
        ))
    }

    fn get_snow_fall_image_for_city(&self, _city: String) -> UnstructuredBinary<String> {
        UnstructuredBinary::from_inline(vec![1, 2, 3], "image/png".to_string())
    }

    fn get_lat_long_for_city(&self, _city: String) -> LocationDetails {
        // For simplicity, we return dummy lat/long values
        LocationDetails {
            lat: 0.0,
            long: 0.0,
            country: "Unknown".to_string(),
            population: 0,
        }
    }

    fn stream_weather_report_for_city(&self, _city: String) -> AgentStream<String> {
        let (writer, stream) = AgentStream::new();
        golem_rust::agentic::spawn_local(async move {
            writer.close().await.expect("close weather report stream");
        });
        stream
    }
}
