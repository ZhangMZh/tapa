#pragma once

#include <cstdint>

#include <tapa.h>

constexpr uint64_t kAxisXorMask = 0xA5A5A5A5A5A5A5A5ULL;

using AxisBeat = tapa::axis<tapa::u<512>>;

void P2pAxisEcho(tapa::istream<AxisBeat>& req, tapa::ostream<AxisBeat>& resp);
