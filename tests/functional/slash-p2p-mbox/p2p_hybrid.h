#pragma once

#include <cstdint>

#include <tapa.h>

constexpr uint32_t kHybridWeightCount = 4;
constexpr uint64_t kHybridLaneXorStep = 0x0101010101010101ULL;

void P2pHybridLinear(tapa::mmap<const tapa::u<512>> weights,
                     tapa::istream<tapa::u<512>>& req,
                     tapa::ostream<tapa::u<512>>& resp, uint32_t bias);
