fn main() {
    use tonic_build::manual::{Builder, Method, Service};
    let method = Method::builder()
        .name("fetch")
        .route_name("Fetch")
        .input_type("crate::Frame")
        .output_type("crate::Frame")
        .codec_path("tonic_prost::ProstCodec")
        .server_streaming()
        .build();
    let service = Service::builder()
        .name("Transfer")
        .package("physical.v1")
        .method(method)
        .build();
    Builder::new().compile(&[service]);
}
