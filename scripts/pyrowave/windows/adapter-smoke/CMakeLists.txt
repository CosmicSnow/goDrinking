cmake_minimum_required(VERSION 3.27)
project(golive_pyrowave_adapter_smoke LANGUAGES CXX)

if (NOT WIN32 OR NOT MSVC OR NOT CMAKE_SIZEOF_VOID_P EQUAL 8)
    message(FATAL_ERROR "Adapter smoke requires native Windows x64 MSVC.")
endif()

foreach(required PYROWAVE_SOURCE VULKAN_INCLUDE PYROWAVE_IMPORT_LIB BRIDGE_SOURCE ABI_INCLUDE SMOKE_SOURCE STAGE_DIR)
    if (NOT DEFINED ${required} OR "${${required}}" STREQUAL "")
        message(FATAL_ERROR "Missing required CMake value: ${required}")
    endif()
endforeach()

foreach(path PYROWAVE_SOURCE VULKAN_INCLUDE PYROWAVE_IMPORT_LIB BRIDGE_SOURCE ABI_INCLUDE SMOKE_SOURCE)
    if (NOT EXISTS "${${path}}")
        message(FATAL_ERROR "Required explicit path does not exist: ${path}=${${path}}")
    endif()
endforeach()

add_executable(golive-pyrowave-adapter-smoke
    "${BRIDGE_SOURCE}"
    "${SMOKE_SOURCE}")
target_compile_features(golive-pyrowave-adapter-smoke PRIVATE cxx_std_17)
target_include_directories(golive-pyrowave-adapter-smoke PRIVATE
    "${ABI_INCLUDE}"
    "${VULKAN_INCLUDE}"
    "${PYROWAVE_SOURCE}")
target_link_libraries(golive-pyrowave-adapter-smoke PRIVATE "${PYROWAVE_IMPORT_LIB}")
target_compile_definitions(golive-pyrowave-adapter-smoke PRIVATE WIN32_LEAN_AND_MEAN NOMINMAX)
set_target_properties(golive-pyrowave-adapter-smoke PROPERTIES
    RUNTIME_OUTPUT_DIRECTORY "${STAGE_DIR}/$<CONFIG>"
    RUNTIME_OUTPUT_DIRECTORY_DEBUG "${STAGE_DIR}/Debug"
    RUNTIME_OUTPUT_DIRECTORY_RELEASE "${STAGE_DIR}/Release"
    RUNTIME_OUTPUT_DIRECTORY_RELWITHDEBINFO "${STAGE_DIR}/RelWithDebInfo"
    RUNTIME_OUTPUT_DIRECTORY_MINSIZEREL "${STAGE_DIR}/MinSizeRel")
