#include <numeric>
#include <span>

int sum(std::span<const int> values) { return std::accumulate(values.begin(), values.end(), 0); }
