fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("emscripten") {
        for flag in [
            "-sMODULARIZE=1",
            "-sEXPORT_NAME=createDatabase",
            "-sENVIRONMENT=worker,node",
            "-sEXPORTED_RUNTIME_METHODS=ccall",
            "-sEXPORTED_FUNCTIONS=_main,_execute_sql",
            "-sALLOW_MEMORY_GROWTH=1",
            "-sINITIAL_MEMORY=100663296",
            "-sMAXIMUM_MEMORY=1073741824",
            "-sSTACK_SIZE=16777216",
            "-sEXIT_RUNTIME=0",
            "-sASSERTIONS=1",
            "-sFILESYSTEM=1",
        ] {
            println!("cargo::rustc-link-arg={flag}");
        }
    }
}
