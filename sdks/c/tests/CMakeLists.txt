cmake_minimum_required(VERSION 3.15)
project(boxlite_c_tests C)

set(CMAKE_C_STANDARD 11)

# Find the BoxLite library
set(BOXLITE_ROOT "${CMAKE_CURRENT_SOURCE_DIR}/../../..")
set(BOXLITE_INCLUDE_DIR "${BOXLITE_ROOT}/sdks/c/include")
set(BOXLITE_LIB_DIR "${BOXLITE_ROOT}/target/debug" CACHE PATH "Directory containing the native SDK library")

# Detect platform and set library name
if(APPLE)
    set(BOXLITE_LIB "${BOXLITE_LIB_DIR}/libboxlite.dylib")
elseif(UNIX)
    set(BOXLITE_LIB "${BOXLITE_LIB_DIR}/libboxlite.so")
else()
    message(FATAL_ERROR "Unsupported platform")
endif()

# Check if library exists
if(NOT EXISTS "${BOXLITE_LIB}")
    message(FATAL_ERROR "BoxLite library not found at ${BOXLITE_LIB}. Please run: make dev:c")
endif()

# Check if header exists
if(NOT EXISTS "${BOXLITE_INCLUDE_DIR}/boxlite.h")
    message(FATAL_ERROR "BoxLite header not found at ${BOXLITE_INCLUDE_DIR}/boxlite.h. Please run: make dev:c")
endif()

# Include directories
include_directories(${BOXLITE_INCLUDE_DIR})

# Test executables.
# Note: lifecycle/execute/streaming/etc. tests were removed when the C SDK
# moved to the post-and-drain callback API; coverage of those code paths now
# lives in the Go SDK + runner integration suite.
set(TEST_TARGETS
    test_agents
    test_agents_opencode
    test_simple_api
    test_complete_outbound_archive
    test_null_callback
    test_socket_address
    test_outbound_revision
    test_volume_ffi
    test_rest
    test_info
    test_images
    test_registries
    test_ssh
    test_ssh_integration
    test_sync_exec
)

foreach(TARGET ${TEST_TARGETS})
    add_executable(${TARGET} ${TARGET}.c)
    target_link_libraries(${TARGET} ${BOXLITE_LIB})
    target_compile_definitions(${TARGET} PRIVATE _XOPEN_SOURCE=700)

    # Set RPATH so the executable can find the dylib
    if(APPLE)
        set_target_properties(${TARGET} PROPERTIES
            BUILD_RPATH "${BOXLITE_LIB_DIR}"
            INSTALL_RPATH "@executable_path/../lib"
        )
    elseif(UNIX)
        set_target_properties(${TARGET} PROPERTIES
            BUILD_RPATH "${BOXLITE_LIB_DIR}"
            INSTALL_RPATH "$ORIGIN/../lib"
        )
    endif()
endforeach()

# Enable testing
enable_testing()

# Register tests
foreach(TARGET ${TEST_TARGETS})
    if(NOT "${TARGET}" STREQUAL "test_agents_opencode")
        add_test(NAME ${TARGET} COMMAND ${TARGET})
    endif()
endforeach()

# Label integration tests (require VM)
set_tests_properties(test_agents PROPERTIES LABELS "unit;ffi")
set_tests_properties(test_simple_api PROPERTIES LABELS "integration")
set_tests_properties(test_complete_outbound_archive PROPERTIES LABELS "integration" TIMEOUT 240)
# test_null_callback only exercises the FFI argument-validation path;
# no VM is required, but we still link the runtime dylib.
set_tests_properties(test_null_callback PROPERTIES LABELS "unit;ffi")
set_tests_properties(test_socket_address PROPERTIES LABELS "unit;ffi")
set_tests_properties(test_outbound_revision PROPERTIES LABELS "unit;ffi")
# test_volume_ffi only exercises signatures and argument validation, so it
# needs no VM either.
set_tests_properties(test_volume_ffi PROPERTIES LABELS "unit;ffi")
# REST runtime construction does no I/O (lazy connect), so it is a
# true unit test — runs under `make test:unit:c` (ctest -L unit).
set_tests_properties(test_rest PROPERTIES LABELS "unit")
set_tests_properties(test_info PROPERTIES LABELS "unit")
# test_images serves the REST side from a forked loopback server and reads the
# local side from an empty cache, so it needs no VM either.
set_tests_properties(test_images PROPERTIES LABELS "unit")
# test_registries is the same: a forked loopback server and a local runtime
# that refuses the handle.
set_tests_properties(test_registries PROPERTIES LABELS "unit")
# test_ssh is the same: a forked loopback REST server carries configure,
# status, disable, and the refusal path, so it needs no VM either.
set_tests_properties(test_ssh PROPERTIES LABELS "unit")
set_tests_properties(test_sync_exec PROPERTIES LABELS "unit")

set_tests_properties(test_ssh_integration PROPERTIES LABELS "integration" TIMEOUT 900)

message(STATUS "BoxLite C Tests Configuration:")
message(STATUS "  Include dir: ${BOXLITE_INCLUDE_DIR}")
message(STATUS "  Library: ${BOXLITE_LIB}")
message(STATUS "  Test targets: ${TEST_TARGETS}")
message(STATUS "")
message(STATUS "Prerequisite: make dev:c")
message(STATUS "")
message(STATUS "To build and run tests:")
message(STATUS "  mkdir -p build && cd build")
message(STATUS "  cmake ..")
message(STATUS "  make")
message(STATUS "  ctest --verbose")
